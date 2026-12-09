use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rayon::ThreadPool;
use reqwest::Client;
use sha2::digest::DynDigest;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::sync::Semaphore;

use crate::backend::_backend::ArchiveFormat;
use crate::tools::lock::{LockTarget, LockedTool};

type Error = Box<dyn std::error::Error + Send + Sync>;

pub(crate) const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

#[allow(clippy::too_many_arguments)]
pub(crate) async fn install_parallel(
	tools: &[(&PathBuf, &LockedTool)],
	target: LockTarget,
	http: &Client,
	semaphore: &Arc<Semaphore>,
	pool: &Arc<ThreadPool>,
	downloads_dir: &Path,
	tools_dir: &Path,
	progress: ArchiveProgressFn,
) -> Vec<Result<(), Error>> {
	let mut handles = Vec::with_capacity(tools.len());
	for (index, &(_, tool)) in tools.iter().enumerate() {
		let install_path = tool.install_path(target);
		let asset = tool.asset_for(target);
		let http = http.clone();
		let semaphore = Arc::clone(semaphore);
		let pool = Arc::clone(pool);
		let downloads_dir = downloads_dir.to_path_buf();
		let tools_dir = tools_dir.to_path_buf();
		let progress = Arc::clone(&progress);
		handles.push(tokio::spawn(async move {
			let result: Result<(), Error> = async {
				// a target with no locked asset fails instead of resolving again
				let asset = asset?;
				// download on the async runtime
				let name = install_path.to_string_lossy().replace(['/', '\\'], "_");
				let path = match semaphore.acquire_owned().await {
					Ok(_permit) => _download_asset(&http, &asset, &downloads_dir, &name, index, &progress).await,
					Err(error) => Err(error.into()),
				}?;
				// extract on the thread pool without holding a download permit
				let (sender, receiver) = tokio::sync::oneshot::channel();
				let extract_progress = Arc::clone(&progress);
				pool.spawn(move || {
					let _ = sender.send(_extract_asset(&path, &tools_dir.join(install_path), &asset, index, &extract_progress));
				});
				receiver.await.unwrap_or_else(|_| Err("extraction task stopped".into()))
			}
			.await;
			progress(ArchiveProgress {
				index,
				stage: ArchiveStage::Extract,
				done: 0,
				total: 0,
				finished: true,
			});
			result
		}));
	}
	// results keep spawn order so they zip with the tools
	let mut results = Vec::with_capacity(handles.len());
	for handle in handles {
		results.push(handle.await.unwrap_or_else(|error| Err(error.into())));
	}
	results
}

async fn _download_asset(http: &Client, asset: &ResolvedAsset, dir: &Path, name: &str, index: usize, progress: &ArchiveProgressFn) -> Result<PathBuf, Error> {
	let on_download = |written: u64| {
		progress(ArchiveProgress {
			index,
			stage: ArchiveStage::Download,
			done: written,
			total: asset.size,
			finished: false,
		})
	};
	let checksum = asset.digest().map_or("", |(_, hex)| hex);
	if checksum.is_empty() {
		return download(http, &asset.url, dir, name, asset.size, None, &on_download).await;
	}
	let mut hasher = Sha256::new();
	let path = download(http, &asset.url, dir, name, asset.size, Some(&mut hasher), &on_download).await?;
	let digest: String = hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect();
	if !digest.eq_ignore_ascii_case(checksum) {
		return Err(format!("sha256 mismatch for {}: expected {checksum}, got {digest}", path.display()).into());
	}
	Ok(path)
}

fn _extract_asset(archive: &Path, dest: &Path, asset: &ResolvedAsset, index: usize, progress: &ArchiveProgressFn) -> Result<(), Error> {
	extract(archive, dest, &asset.format, &|read: u64| {
		progress(ArchiveProgress {
			index,
			stage: ArchiveStage::Extract,
			done: read.min(asset.size),
			total: asset.size,
			finished: false,
		})
	})?;
	let _ = std::fs::remove_file(archive);
	Ok(())
}

async fn download(
	http: &Client,
	url: &str,
	dir: &Path,
	name: &str,
	size: u64,
	mut hasher: Option<&mut (dyn DynDigest + Send)>,
	progress: &(dyn Fn(u64) + Sync),
) -> Result<PathBuf, Error> {
	let path = dir.join(name);
	let part = dir.join(format!("{name}.part"));
	// report before connecting so the row shows while waiting for the response
	progress(0);
	let mut response = http.get(url).send().await?.error_for_status()?;
	let mut file = tokio::fs::File::create(&part).await?;
	let (mut written, mut last) = (0u64, Instant::now());
	while let Some(chunk) = response.chunk().await? {
		written += chunk.len() as u64;
		file.write_all(&chunk).await?;
		if let Some(hasher) = &mut hasher {
			hasher.update(&chunk);
		}
		if last.elapsed() >= PROGRESS_INTERVAL {
			progress(written);
			last = Instant::now();
		}
	}
	file.flush().await?;
	drop(file);
	if written != size {
		return Err(format!("size mismatch for {}: expected {size}, got {written}", path.display()).into());
	}
	tokio::fs::rename(&part, &path).await?;
	progress(written);
	Ok(path)
}

fn extract(archive: &Path, dest: &Path, format: &ArchiveFormat, progress: &(dyn Fn(u64) + Sync)) -> Result<(), Error> {
	std::fs::create_dir_all(dest.parent().ok_or("invalid install path")?)?;
	let name = archive.file_name().and_then(|name| name.to_str()).ok_or("invalid archive path")?;
	let temp = archive.with_file_name(format!("{name}.tmp"));
	let _ = std::fs::remove_dir_all(&temp);
	std::fs::create_dir_all(&temp)?;
	let file = std::fs::File::open(archive)?;
	let total = file.metadata()?.len();
	let file = ProgressReader::new(file, progress);
	progress(0);
	match format {
		ArchiveFormat::TarGz => {
			let decoder = flate2::read::GzDecoder::new(file);
			let mut archive = tar::Archive::new(decoder);
			for entry in archive.entries()? {
				entry?.unpack_in(&temp)?;
			}
		}
		ArchiveFormat::TarXz => {
			let decoder = liblzma::read::XzDecoder::new(file);
			let mut archive = tar::Archive::new(decoder);
			for entry in archive.entries()? {
				entry?.unpack_in(&temp)?;
			}
		}
		ArchiveFormat::TarZst => {
			let decoder = zstd::stream::read::Decoder::new(file)?;
			let mut archive = tar::Archive::new(decoder);
			for entry in archive.entries()? {
				entry?.unpack_in(&temp)?;
			}
		}
		ArchiveFormat::Zip => {
			let mut archive = zip::ZipArchive::new(file)?;
			archive.extract(&temp)?;
		}
	}
	// descends through single-child directories to strip wrapper directories
	let mut source = temp.clone();
	loop {
		let mut entries = std::fs::read_dir(&source)?;
		let Some(entry) = entries.next() else {
			break;
		};
		let entry = entry?;
		if !entry.file_type()?.is_dir() || entries.next().is_some() {
			break;
		}
		source = entry.path();
	}
	if dest.exists() {
		std::fs::remove_dir_all(dest)?;
	}
	std::fs::rename(&source, dest)?;
	// removes the temporary tree when the source was a nested directory
	if source != temp {
		let _ = std::fs::remove_dir_all(&temp);
	}
	progress(total);
	Ok(())
}

struct ProgressReader<'a, R> {
	inner: R,
	done: u64,
	last: Instant,
	progress: &'a (dyn Fn(u64) + Sync),
}

impl<'a, R> ProgressReader<'a, R> {
	fn new(inner: R, progress: &'a (dyn Fn(u64) + Sync)) -> Self {
		Self {
			inner,
			done: 0,
			last: Instant::now(),
			progress,
		}
	}
}

impl<R: Read> Read for ProgressReader<'_, R> {
	fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
		let read = self.inner.read(buf)?;
		self.done += read as u64;
		if read > 0 && self.last.elapsed() >= PROGRESS_INTERVAL {
			(self.progress)(self.done);
			self.last = Instant::now();
		}
		Ok(read)
	}
}

// zip needs seek to jump between entries
impl<R: Seek> Seek for ProgressReader<'_, R> {
	fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
		self.inner.seek(pos)
	}
}

// the asset this host installs, reduced to what the download needs
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ResolvedAsset {
	pub(crate) url: String,
	pub(crate) size: u64,
	pub(crate) format: ArchiveFormat,
	pub(crate) integrity: String,
}

impl ResolvedAsset {
	pub(crate) fn digest(&self) -> Option<(&str, &str)> {
		self.integrity.split_once(':')
	}
}

pub(crate) type ArchiveProgressFn = Arc<dyn Fn(ArchiveProgress) + Send + Sync>;

pub(crate) struct ArchiveProgress {
	pub(crate) index: usize,
	pub(crate) stage: ArchiveStage,
	pub(crate) done: u64,
	pub(crate) total: u64,
	pub(crate) finished: bool,
}

pub(crate) enum ArchiveStage {
	Download,
	Extract,
}

#[cfg(test)]
mod install_parallel_tests {
	use std::sync::{Arc, LazyLock, Mutex};
	use std::time::Duration;

	use wiremock::matchers::{method, path};
	use wiremock::{Mock, MockServer, ResponseTemplate};

	use super::extract_tests::{tar_gz, tar_xz, tar_zst, zip_bytes};
	use super::*;
	use crate::tools::lock::{GithubAsset, GithubLock};
	use crate::tools::tool_spec::GithubIdentity;
	use crate::tools::version::Version;

	fn http() -> Client {
		Client::builder().user_agent(concat!("outpost/", env!("CARGO_PKG_VERSION"))).build().unwrap()
	}

	fn _locked(full_name: &str, url: String, size: u64, format: ArchiveFormat, integrity: &str) -> LockedTool {
		LockedTool::Github(GithubLock {
			identity: GithubIdentity {
				api_url: String::new(),
				full_name: full_name.to_owned(),
				lane: String::new(),
				requested: Version::parse("1.0.0"),
			},
			tag_name: "v1.0.0".to_owned(),
			assets: vec![GithubAsset {
				targets: vec![LockTarget::X86_64LinuxGnu],
				url,
				size,
				format,
				integrity: integrity.to_owned(),
			}],
		})
	}

	// install_parallel ignores the lock path so every entry shares one
	fn _tools(locked: &[LockedTool]) -> Vec<(&'static PathBuf, &LockedTool)> {
		static LOCK_PATH: LazyLock<PathBuf> = LazyLock::new(|| PathBuf::from("outpost.lock"));
		locked.iter().map(|tool| (&*LOCK_PATH, tool)).collect()
	}

	fn _progress_events() -> (ArchiveProgressFn, Arc<Mutex<Vec<ArchiveProgress>>>) {
		let events = Arc::new(Mutex::new(Vec::new()));
		let progress: ArchiveProgressFn = {
			let events = Arc::clone(&events);
			Arc::new(move |event| events.lock().unwrap().push(event))
		};
		(progress, events)
	}

	#[tokio::test]
	async fn extracts_before_all_downloads_finish() {
		let server = MockServer::start().await;
		let fast = tar_gz(&[("tool", b"fast")]);
		let slow = tar_gz(&[("tool", b"slow")]);
		let fast_url = format!("{}/fast.tar.gz", server.uri());
		let slow_url = format!("{}/slow.tar.gz", server.uri());
		Mock::given(method("GET"))
			.and(path("/fast.tar.gz"))
			.respond_with(ResponseTemplate::new(200).set_body_bytes(fast.clone()))
			.mount(&server)
			.await;
		Mock::given(method("GET"))
			.and(path("/slow.tar.gz"))
			.respond_with(ResponseTemplate::new(200).set_body_bytes(slow.clone()).set_delay(Duration::from_secs(2)))
			.mount(&server)
			.await;
		#[rustfmt::skip]
		let locked = [
			_locked("owner/fast", fast_url, fast.len() as u64, ArchiveFormat::TarGz, ""),
			_locked("owner/slow", slow_url, slow.len() as u64, ArchiveFormat::TarGz, ""),
		];
		let dir = tempfile::tempdir().unwrap();
		let downloads = dir.path().join("downloads");
		let tools = dir.path().join("tools");
		std::fs::create_dir_all(&downloads).unwrap();
		std::fs::create_dir_all(&tools).unwrap();
		let (progress, events) = _progress_events();
		let installs = install_parallel(
			&_tools(&locked),
			LockTarget::X86_64LinuxGnu,
			&http(),
			&Arc::new(Semaphore::new(8)),
			&Arc::new(rayon::ThreadPoolBuilder::new().build().unwrap()),
			&downloads,
			&tools,
			progress,
		)
		.await;
		assert!(installs.iter().all(Result::is_ok));
		assert_eq!(std::fs::read(tools.join("github_owner_fast/1.0.0/tool")).unwrap(), b"fast");
		assert_eq!(std::fs::read(tools.join("github_owner_slow/1.0.0/tool")).unwrap(), b"slow");
		let events = events.lock().unwrap();
		let fast_extract_done = events
			.iter()
			.position(|event| event.index == 0 && event.finished)
			.expect("fast extraction never completed");
		let slow_download_done = events
			.iter()
			.position(|event| event.index == 1 && matches!(&event.stage, ArchiveStage::Download) && event.done == event.total)
			.expect("slow download never completed");
		assert!(fast_extract_done < slow_download_done, "extraction waited for every download");
	}

	#[tokio::test]
	async fn extracts_every_format() {
		let server = MockServer::start().await;
		let tar_gz_body = tar_gz(&[("tool", b"one")]);
		let tar_xz_body = tar_xz(&[("tool", b"two")]);
		let tar_zst_body = tar_zst(&[("tool", b"three")]);
		let zip_body = zip_bytes(&[("tool", b"four")]);
		let tar_gz_url = format!("{}/tool.tar.gz", server.uri());
		let tar_xz_url = format!("{}/tool.tar.xz", server.uri());
		let tar_zst_url = format!("{}/tool.tar.zst", server.uri());
		let zip_url = format!("{}/tool.zip", server.uri());
		Mock::given(method("GET"))
			.and(path("/tool.tar.gz"))
			.respond_with(ResponseTemplate::new(200).set_body_bytes(tar_gz_body.clone()))
			.mount(&server)
			.await;
		Mock::given(method("GET"))
			.and(path("/tool.tar.xz"))
			.respond_with(ResponseTemplate::new(200).set_body_bytes(tar_xz_body.clone()))
			.mount(&server)
			.await;
		Mock::given(method("GET"))
			.and(path("/tool.tar.zst"))
			.respond_with(ResponseTemplate::new(200).set_body_bytes(tar_zst_body.clone()))
			.mount(&server)
			.await;
		Mock::given(method("GET"))
			.and(path("/tool.zip"))
			.respond_with(ResponseTemplate::new(200).set_body_bytes(zip_body.clone()))
			.mount(&server)
			.await;
		#[rustfmt::skip]
		let locked = [
			_locked("owner/tar-gz", tar_gz_url, tar_gz_body.len() as u64, ArchiveFormat::TarGz, ""),
			_locked("owner/tar-xz", tar_xz_url, tar_xz_body.len() as u64, ArchiveFormat::TarXz, ""),
			_locked("owner/tar-zst", tar_zst_url, tar_zst_body.len() as u64, ArchiveFormat::TarZst, ""),
			_locked("owner/zip", zip_url, zip_body.len() as u64, ArchiveFormat::Zip, ""),
		];
		let dir = tempfile::tempdir().unwrap();
		let downloads = dir.path().join("downloads");
		let tools = dir.path().join("tools");
		std::fs::create_dir_all(&downloads).unwrap();
		std::fs::create_dir_all(&tools).unwrap();
		let progress: ArchiveProgressFn = Arc::new(|_| {});
		let installs = install_parallel(
			&_tools(&locked),
			LockTarget::X86_64LinuxGnu,
			&http(),
			&Arc::new(Semaphore::new(8)),
			&Arc::new(rayon::ThreadPoolBuilder::new().build().unwrap()),
			&downloads,
			&tools,
			progress,
		)
		.await;
		assert!(installs.iter().all(Result::is_ok));
		assert_eq!(std::fs::read(tools.join("github_owner_tar_gz/1.0.0/tool")).unwrap(), b"one");
		assert_eq!(std::fs::read(tools.join("github_owner_tar_xz/1.0.0/tool")).unwrap(), b"two");
		assert_eq!(std::fs::read(tools.join("github_owner_tar_zst/1.0.0/tool")).unwrap(), b"three");
		assert_eq!(std::fs::read(tools.join("github_owner_zip/1.0.0/tool")).unwrap(), b"four");
	}

	#[tokio::test]
	async fn isolates_download_and_extraction_failures() {
		let server = MockServer::start().await;
		let good = tar_gz(&[("tool", b"good")]);
		let good_checksum: String = Sha256::digest(&good).iter().map(|byte| format!("{byte:02x}")).collect();
		let corrupt = b"not an archive".to_vec();
		let good_url = format!("{}/good.tar.gz", server.uri());
		let missing_url = format!("{}/missing.tar.gz", server.uri());
		let corrupt_url = format!("{}/corrupt.tar.gz", server.uri());
		Mock::given(method("GET"))
			.and(path("/good.tar.gz"))
			.respond_with(ResponseTemplate::new(200).set_body_bytes(good.clone()))
			.mount(&server)
			.await;
		Mock::given(method("GET"))
			.and(path("/missing.tar.gz"))
			.respond_with(ResponseTemplate::new(404))
			.mount(&server)
			.await;
		Mock::given(method("GET"))
			.and(path("/corrupt.tar.gz"))
			.respond_with(ResponseTemplate::new(200).set_body_bytes(corrupt.clone()))
			.mount(&server)
			.await;
		#[rustfmt::skip]
		let locked = [
			_locked("owner/good", good_url.clone(), good.len() as u64, ArchiveFormat::TarGz, &format!("sha256:{good_checksum}")),
			_locked("owner/tampered", good_url, good.len() as u64, ArchiveFormat::TarGz, &format!("sha256:{}", "0".repeat(64))),
			_locked("owner/missing", missing_url, 4, ArchiveFormat::TarGz, ""),
			_locked("owner/corrupt", corrupt_url, corrupt.len() as u64, ArchiveFormat::TarGz, ""),
		];
		let dir = tempfile::tempdir().unwrap();
		let downloads = dir.path().join("downloads");
		let tools = dir.path().join("tools");
		std::fs::create_dir_all(&downloads).unwrap();
		std::fs::create_dir_all(&tools).unwrap();
		let progress: ArchiveProgressFn = Arc::new(|_| {});
		let installs = install_parallel(
			&_tools(&locked),
			LockTarget::X86_64LinuxGnu,
			&http(),
			&Arc::new(Semaphore::new(8)),
			&Arc::new(rayon::ThreadPoolBuilder::new().build().unwrap()),
			&downloads,
			&tools,
			progress,
		)
		.await;
		assert!(installs[0].is_ok());
		// a checksum mismatch fails before extraction
		assert!(installs[1].as_ref().unwrap_err().to_string().contains("sha256 mismatch"));
		assert!(installs[2].is_err());
		assert!(installs[3].is_err());
		assert_eq!(std::fs::read(tools.join("github_owner_good/1.0.0/tool")).unwrap(), b"good");
		assert!(!tools.join("github_owner_tampered/1.0.0").exists());
		assert!(!tools.join("github_owner_missing/1.0.0").exists());
		assert!(!tools.join("github_owner_corrupt/1.0.0").exists());
		// successful extractions delete their archive and failed ones keep it
		assert!(!downloads.join("github_owner_good_1.0.0").exists());
		assert!(downloads.join("github_owner_tampered_1.0.0").exists());
		assert!(downloads.join("github_owner_corrupt_1.0.0").exists());
	}

	#[tokio::test]
	async fn reports_progress_per_tool() {
		let server = MockServer::start().await;
		let body = tar_gz(&[("tool", b"binary")]);
		let first_url = format!("{}/first.tar.gz", server.uri());
		let second_url = format!("{}/second.tar.gz", server.uri());
		Mock::given(method("GET"))
			.and(path("/first.tar.gz"))
			.respond_with(ResponseTemplate::new(200).set_body_bytes(body.clone()))
			.mount(&server)
			.await;
		Mock::given(method("GET"))
			.and(path("/second.tar.gz"))
			.respond_with(ResponseTemplate::new(200).set_body_bytes(body.clone()))
			.mount(&server)
			.await;
		#[rustfmt::skip]
		let locked = [
			_locked("owner/first", first_url, body.len() as u64, ArchiveFormat::TarGz, ""),
			_locked("owner/second", second_url, body.len() as u64, ArchiveFormat::TarGz, ""),
		];
		let dir = tempfile::tempdir().unwrap();
		let downloads = dir.path().join("downloads");
		let tools = dir.path().join("tools");
		std::fs::create_dir_all(&downloads).unwrap();
		std::fs::create_dir_all(&tools).unwrap();
		let (progress, events) = _progress_events();
		let installs = install_parallel(
			&_tools(&locked),
			LockTarget::X86_64LinuxGnu,
			&http(),
			&Arc::new(Semaphore::new(8)),
			&Arc::new(rayon::ThreadPoolBuilder::new().build().unwrap()),
			&downloads,
			&tools,
			progress,
		)
		.await;
		assert!(installs.iter().all(Result::is_ok));
		assert_eq!(std::fs::read(tools.join("github_owner_first/1.0.0/tool")).unwrap(), b"binary");
		assert_eq!(std::fs::read(tools.join("github_owner_second/1.0.0/tool")).unwrap(), b"binary");
		let events = events.lock().unwrap();
		for index in 0..2 {
			let download: Vec<_> = events
				.iter()
				.filter(|event| event.index == index && matches!(&event.stage, ArchiveStage::Download))
				.collect();
			let extract: Vec<_> = events
				.iter()
				.filter(|event| event.index == index && matches!(&event.stage, ArchiveStage::Extract) && !event.finished)
				.collect();
			let total = download.first().expect("missing download event").total;
			assert!(total > 0);
			assert!(download.iter().any(|event| event.done == 0), "tool {index} has no download start");
			assert!(download.iter().any(|event| event.done == total), "tool {index} has no download finish");
			assert!(extract.iter().any(|event| event.done == 0), "tool {index} has no extraction start");
			assert!(extract.iter().any(|event| event.done == total), "tool {index} has no extraction finish");
			#[rustfmt::skip]
			assert!(download.windows(2).all(|pair| pair[0].done <= pair[1].done), "tool {index} download progress went backward");
			#[rustfmt::skip]
			assert!(extract.windows(2).all(|pair| pair[0].done <= pair[1].done), "tool {index} extraction progress went backward");
			let last_download = events
				.iter()
				.rposition(|event| event.index == index && matches!(&event.stage, ArchiveStage::Download))
				.unwrap();
			let first_extract = events
				.iter()
				.position(|event| event.index == index && matches!(&event.stage, ArchiveStage::Extract))
				.unwrap();
			assert!(last_download < first_extract, "tool {index} extracted before its download finished");
		}
	}
}

#[cfg(test)]
mod download_tests {
	use wiremock::matchers::{method, path};
	use wiremock::{Mock, MockServer, ResponseTemplate};

	use super::*;

	fn http() -> Client {
		Client::builder().user_agent(concat!("outpost/", env!("CARGO_PKG_VERSION"))).build().unwrap()
	}

	async fn serve(body: Vec<u8>, status: u16) -> MockServer {
		let server = MockServer::start().await;
		Mock::given(method("GET"))
			.and(path("/asset.tar.gz"))
			.respond_with(ResponseTemplate::new(status).set_body_bytes(body))
			.mount(&server)
			.await;
		server
	}

	#[tokio::test]
	async fn downloads_and_renames_part_file() {
		let server = serve(b"payload".to_vec(), 200).await;
		let dir = tempfile::tempdir().unwrap();
		let path = download(&http(), &format!("{}/asset.tar.gz", server.uri()), dir.path(), "asset.tar.gz", 7, None, &|_| {})
			.await
			.unwrap();
		assert_eq!(std::fs::read(&path).unwrap(), b"payload");
		assert!(!dir.path().join("asset.tar.gz.part").exists());
	}

	#[tokio::test]
	async fn streams_large_body() {
		let body = vec![b'x'; 1024 * 1024];
		let size = body.len() as u64;
		let server = serve(body, 200).await;
		let dir = tempfile::tempdir().unwrap();
		let path = download(&http(), &format!("{}/asset.tar.gz", server.uri()), dir.path(), "asset.tar.gz", size, None, &|_| {})
			.await
			.unwrap();
		assert_eq!(std::fs::read(&path).unwrap().len() as u64, size);
	}

	#[tokio::test]
	async fn rejects_size_mismatch() {
		let server = serve(b"payload".to_vec(), 200).await;
		let dir = tempfile::tempdir().unwrap();
		let error = download(&http(), &format!("{}/asset.tar.gz", server.uri()), dir.path(), "asset.tar.gz", 1, None, &|_| {})
			.await
			.unwrap_err();
		assert!(error.to_string().contains("size mismatch"), "{error}");
		assert!(!dir.path().join("asset.tar.gz").exists());
		assert!(dir.path().join("asset.tar.gz.part").exists());
	}

	#[tokio::test]
	async fn propagates_http_status() {
		let server = serve(Vec::new(), 404).await;
		let dir = tempfile::tempdir().unwrap();
		let error = download(&http(), &format!("{}/asset.tar.gz", server.uri()), dir.path(), "asset.tar.gz", 7, None, &|_| {})
			.await
			.is_err();
		assert!(error);
		assert!(!dir.path().join("asset.tar.gz").exists());
		assert!(!dir.path().join("asset.tar.gz.part").exists());
	}
}

#[cfg(test)]
mod extract_tests {
	use std::io::{Cursor, Write};

	use flate2::Compression;
	use flate2::write::GzEncoder;
	use liblzma::write::XzEncoder;
	use tar::{Builder, Header};
	use zip::ZipWriter;
	use zip::write::SimpleFileOptions;
	use zstd::stream::write::Encoder as ZstdEncoder;

	use super::*;

	fn tar<W: Write>(writer: W, files: &[(&str, &[u8])]) -> W {
		let mut builder = Builder::new(writer);
		for (path, data) in files {
			let mut header = Header::new_gnu();
			header.set_size(data.len() as u64);
			header.set_mode(0o644);
			builder.append_data(&mut header, path, *data).unwrap();
		}
		builder.into_inner().unwrap()
	}

	pub(super) fn tar_gz(files: &[(&str, &[u8])]) -> Vec<u8> {
		tar(GzEncoder::new(Vec::new(), Compression::default()), files).finish().unwrap()
	}

	pub(super) fn tar_xz(files: &[(&str, &[u8])]) -> Vec<u8> {
		tar(XzEncoder::new(Vec::new(), 6), files).finish().unwrap()
	}

	pub(super) fn tar_zst(files: &[(&str, &[u8])]) -> Vec<u8> {
		tar(ZstdEncoder::new(Vec::new(), 0).unwrap(), files).finish().unwrap()
	}

	pub(super) fn zip_bytes(files: &[(&str, &[u8])]) -> Vec<u8> {
		let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
		for (path, data) in files {
			writer.start_file(*path, SimpleFileOptions::default()).unwrap();
			writer.write_all(data).unwrap();
		}
		writer.finish().unwrap().into_inner()
	}

	#[test]
	fn extracts_tar_gz() {
		let dir = tempfile::tempdir().unwrap();
		let archive = dir.path().join("tool.tar.gz");
		std::fs::write(&archive, tar_gz(&[("tool-1.0.0/example-tool", b"binary")])).unwrap();
		let dest = dir.path().join("tools/owner_repo/1.0.0");
		extract(&archive, &dest, &ArchiveFormat::TarGz, &|_| {}).unwrap();
		assert_eq!(std::fs::read(dest.join("example-tool")).unwrap(), b"binary");
		assert!(!dir.path().join("tool.tar.gz.tmp").exists());
	}

	#[test]
	fn extracts_tar_xz() {
		let dir = tempfile::tempdir().unwrap();
		let archive = dir.path().join("tool.tar.xz");
		std::fs::write(&archive, tar_xz(&[("tool-1.0.0/example-tool", b"binary")])).unwrap();
		let dest = dir.path().join("tools/owner_repo/1.0.0");
		extract(&archive, &dest, &ArchiveFormat::TarXz, &|_| {}).unwrap();
		assert_eq!(std::fs::read(dest.join("example-tool")).unwrap(), b"binary");
		assert!(!dir.path().join("tool.tar.xz.tmp").exists());
	}

	#[test]
	fn extracts_tar_zst() {
		let dir = tempfile::tempdir().unwrap();
		let archive = dir.path().join("tool.tar.zst");
		std::fs::write(&archive, tar_zst(&[("tool-1.0.0/example-tool", b"binary")])).unwrap();
		let dest = dir.path().join("tools/owner_repo/1.0.0");
		extract(&archive, &dest, &ArchiveFormat::TarZst, &|_| {}).unwrap();
		assert_eq!(std::fs::read(dest.join("example-tool")).unwrap(), b"binary");
		assert!(!dir.path().join("tool.tar.zst.tmp").exists());
	}

	#[test]
	fn extracts_zip() {
		let dir = tempfile::tempdir().unwrap();
		let archive = dir.path().join("tool.zip");
		std::fs::write(&archive, zip_bytes(&[("tool-1.0.0/tool.exe", b"binary")])).unwrap();
		let dest = dir.path().join("tools/owner_repo/1.0.0");
		extract(&archive, &dest, &ArchiveFormat::Zip, &|_| {}).unwrap();
		assert_eq!(std::fs::read(dest.join("tool.exe")).unwrap(), b"binary");
		assert!(!dir.path().join("tool.zip.tmp").exists());
	}

	#[test]
	fn keeps_single_top_level_file() {
		let dir = tempfile::tempdir().unwrap();
		let archive = dir.path().join("tool.tar.gz");
		std::fs::write(&archive, tar_gz(&[("tool", b"binary")])).unwrap();
		let dest = dir.path().join("tools/owner_repo/1.0.0");
		extract(&archive, &dest, &ArchiveFormat::TarGz, &|_| {}).unwrap();
		assert_eq!(std::fs::read(dest.join("tool")).unwrap(), b"binary");
		assert!(!dir.path().join("tool.tar.gz.tmp").exists());
	}

	#[test]
	fn keeps_multiple_top_level_entries() {
		let dir = tempfile::tempdir().unwrap();
		let archive = dir.path().join("tool.tar.gz");
		std::fs::write(&archive, tar_gz(&[("bin/tool", b"binary"), ("LICENSE", b"license")])).unwrap();
		let dest = dir.path().join("tools/owner_repo/1.0.0");
		extract(&archive, &dest, &ArchiveFormat::TarGz, &|_| {}).unwrap();
		assert_eq!(std::fs::read(dest.join("bin/tool")).unwrap(), b"binary");
		assert_eq!(std::fs::read(dest.join("LICENSE")).unwrap(), b"license");
	}

	#[test]
	fn strips_nested_wrapper_directories() {
		let dir = tempfile::tempdir().unwrap();
		let archive = dir.path().join("tool.tar.gz");
		std::fs::write(&archive, tar_gz(&[("path/to/tool", b"binary")])).unwrap();
		let dest = dir.path().join("tools/owner_repo/1.0.0");
		extract(&archive, &dest, &ArchiveFormat::TarGz, &|_| {}).unwrap();
		assert_eq!(std::fs::read(dest.join("tool")).unwrap(), b"binary");
		assert!(!dir.path().join("tool.tar.gz.tmp").exists());
	}

	#[test]
	fn strips_wrapper_with_same_name_as_child() {
		let dir = tempfile::tempdir().unwrap();
		let archive = dir.path().join("tool.tar.gz");
		std::fs::write(&archive, tar_gz(&[("tool/tool", b"binary")])).unwrap();
		let dest = dir.path().join("tools/owner_repo/1.0.0");
		extract(&archive, &dest, &ArchiveFormat::TarGz, &|_| {}).unwrap();
		assert_eq!(std::fs::read(dest.join("tool")).unwrap(), b"binary");
	}

	#[test]
	fn replaces_existing_destination() {
		let dir = tempfile::tempdir().unwrap();
		let dest = dir.path().join("tools/tool");
		std::fs::create_dir_all(&dest).unwrap();
		std::fs::write(dest.join("stale"), b"old").unwrap();
		let archive = dir.path().join("downloads/tool.tar.gz");
		std::fs::create_dir_all(archive.parent().unwrap()).unwrap();
		std::fs::write(&archive, tar_gz(&[("tool-1.0.0/fresh", b"new")])).unwrap();
		extract(&archive, &dest, &ArchiveFormat::TarGz, &|_| {}).unwrap();
		assert!(!dest.join("stale").exists());
		assert_eq!(std::fs::read(dest.join("fresh")).unwrap(), b"new");
		assert!(!dir.path().join("downloads/tool.tar.gz.tmp").exists());
	}

	#[test]
	fn keeps_destination_on_corrupt_archive() {
		let dir = tempfile::tempdir().unwrap();
		let dest = dir.path().join("tools/tool");
		std::fs::create_dir_all(&dest).unwrap();
		std::fs::write(dest.join("keep"), b"old").unwrap();
		let archive = dir.path().join("downloads/corrupt.tar.gz");
		std::fs::create_dir_all(archive.parent().unwrap()).unwrap();
		std::fs::write(&archive, b"not an archive").unwrap();
		assert!(extract(&archive, &dest, &ArchiveFormat::TarGz, &|_| {}).is_err());
		assert_eq!(std::fs::read(dest.join("keep")).unwrap(), b"old");
	}
}
