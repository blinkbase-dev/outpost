use std::collections::BTreeMap;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rayon::ThreadPool;
use reqwest::Client;
use sha2::digest::DynDigest;
use sha2::{Digest, Sha256, Sha512};
use tokio::io::AsyncWriteExt;
use tokio::sync::Semaphore;

use crate::backend::_backend::ArchiveFormat;
use crate::backend::aqua;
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
	let on_download = |written: u64, total: u64| {
		progress(ArchiveProgress {
			index,
			stage: ArchiveStage::Download,
			done: written,
			total,
			finished: false,
		})
	};
	let Some((algorithm, checksum)) = asset.digest() else {
		return download(http, &asset.url, dir, name, asset.size, None, &on_download).await;
	};
	let mut hasher: Box<dyn DynDigest + Send> = match algorithm {
		"sha256" => Box::new(Sha256::new()),
		"sha512" => Box::new(Sha512::new()),
		_ => return Err(format!("unsupported checksum algorithm '{algorithm}' for {}", asset.url).into()),
	};
	let path = download(http, &asset.url, dir, name, asset.size, Some(&mut *hasher), &on_download).await?;
	let digest: String = hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect();
	if !digest.eq_ignore_ascii_case(checksum) {
		return Err(format!("{algorithm} mismatch for {}: expected {checksum}, got {digest}", path.display()).into());
	}
	Ok(path)
}

fn _extract_asset(archive: &Path, dest: &Path, asset: &ResolvedAsset, index: usize, progress: &ArchiveProgressFn) -> Result<(), Error> {
	let size = match asset.size {
		Some(size) => size,
		None => std::fs::metadata(archive)?.len(),
	};
	extract(archive, dest, &asset.format, asset.files.as_ref(), asset.strip_wrappers, &|read: u64| {
		progress(ArchiveProgress {
			index,
			stage: ArchiveStage::Extract,
			done: read.min(size),
			total: size,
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
	size: Option<u64>,
	mut hasher: Option<&mut (dyn DynDigest + Send)>,
	progress: &(dyn Fn(u64, u64) + Sync),
) -> Result<PathBuf, Error> {
	let path = dir.join(name);
	let part = dir.join(format!("{name}.part"));
	// report before connecting so the row shows while waiting for the response
	progress(0, size.unwrap_or_default());
	let mut response = http.get(url).send().await?.error_for_status()?;
	let total = size.or(response.content_length()).unwrap_or_default();
	// report again so the speed counts from the response
	progress(0, total);
	let mut file = tokio::fs::File::create(&part).await?;
	let (mut written, mut last) = (0u64, Instant::now());
	while let Some(chunk) = response.chunk().await? {
		written += chunk.len() as u64;
		file.write_all(&chunk).await?;
		if let Some(hasher) = &mut hasher {
			hasher.update(&chunk);
		}
		if last.elapsed() >= PROGRESS_INTERVAL {
			progress(written, total);
			last = Instant::now();
		}
	}
	file.flush().await?;
	drop(file);
	if let Some(size) = size.filter(|size| *size != written) {
		return Err(format!("size mismatch for {}: expected {size}, got {written}", path.display()).into());
	}
	tokio::fs::rename(&part, &path).await?;
	progress(written, total);
	Ok(path)
}

fn extract(
	archive: &Path,
	dest: &Path,
	format: &ArchiveFormat,
	files: Option<&BTreeMap<String, String>>,
	strip_wrappers: bool,
	progress: &(dyn Fn(u64) + Sync),
) -> Result<(), Error> {
	std::fs::create_dir_all(dest.parent().ok_or("invalid install path")?)?;
	let name = archive.file_name().and_then(|name| name.to_str()).ok_or("invalid archive path")?;
	let temp = archive.with_file_name(format!("{name}.tmp"));
	let _ = std::fs::remove_dir_all(&temp);
	std::fs::create_dir_all(&temp)?;
	let file = std::fs::File::open(archive)?;
	let total = file.metadata()?.len();
	let reader = ProgressReader::new(file, progress);
	progress(0);
	// a single file download has only one file, and any other commands are links to it
	let file = files.and_then(|files| files.values().next());
	let file_path = file.map(|file| temp.join(file)).ok_or("the lock has no name for the downloaded file");
	match format {
		ArchiveFormat::Raw => {
			drop(reader); // windows cannot move the folder later while a file inside it is open
			std::fs::rename(archive, file_path?)?;
		}
		ArchiveFormat::Gz => {
			let mut decoder = flate2::read::MultiGzDecoder::new(reader);
			io::copy(&mut decoder, &mut std::fs::File::create(file_path?)?)?;
		}
		ArchiveFormat::Xz => {
			let mut decoder = liblzma::read::XzDecoder::new_multi_decoder(reader);
			io::copy(&mut decoder, &mut std::fs::File::create(file_path?)?)?;
		}
		ArchiveFormat::Zst => {
			let mut decoder = zstd::stream::read::Decoder::new(reader)?;
			io::copy(&mut decoder, &mut std::fs::File::create(file_path?)?)?;
		}
		ArchiveFormat::Tar => {
			let mut archive = tar::Archive::new(reader);
			for entry in archive.entries()? {
				entry?.unpack_in(&temp)?;
			}
		}
		ArchiveFormat::TarGz => {
			let decoder = flate2::read::MultiGzDecoder::new(reader);
			let mut archive = tar::Archive::new(decoder);
			for entry in archive.entries()? {
				entry?.unpack_in(&temp)?;
			}
		}
		ArchiveFormat::TarXz => {
			let decoder = liblzma::read::XzDecoder::new_multi_decoder(reader);
			let mut archive = tar::Archive::new(decoder);
			for entry in archive.entries()? {
				entry?.unpack_in(&temp)?;
			}
		}
		ArchiveFormat::TarZst => {
			let decoder = zstd::stream::read::Decoder::new(reader)?;
			let mut archive = tar::Archive::new(decoder);
			for entry in archive.entries()? {
				entry?.unpack_in(&temp)?;
			}
		}
		ArchiveFormat::Zip => {
			let mut archive = zip::ZipArchive::new(reader)?;
			archive.extract(&temp)?;
		}
	}
	// descends through single-child directories to strip wrapper directories
	let mut source = temp.clone();
	if strip_wrappers {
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
	}
	if let Some(files) = files {
		_prepare_files(&source, files)?;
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

fn _prepare_files(dir: &Path, files: &BTreeMap<String, String>) -> Result<(), Error> {
	for (command, file) in files {
		let path = dir.join(file);
		if !path.is_file() {
			return Err(format!("file '{file}' of command '{command}' is not in the download").into());
		}
		// some archives do not store the permission
		#[cfg(unix)]
		{
			use std::os::unix::fs::PermissionsExt;
			std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
		}
		let binary_path = dir.join(aqua::binary_path(command, file));
		// some systems ignore case, so names that differ can still be the same file
		if binary_path.canonicalize().ok() != Some(path.canonicalize()?) {
			std::fs::hard_link(&path, &binary_path).map_err(|error| format!("failed to link command '{command}' to '{file}': {error}"))?; // windows symlinks need extra rights
		}
	}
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
	pub(crate) size: Option<u64>, // some servers do not report one
	pub(crate) format: ArchiveFormat,
	pub(crate) integrity: String,
	pub(crate) strip_wrappers: bool,                    // aqua file paths include the wrapper directories
	pub(crate) files: Option<BTreeMap<String, String>>, // missing for archives whose binaries are only found after install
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
	use std::sync::{Arc, LazyLock};
	use std::time::Duration;

	use wiremock::matchers::{method, path};
	use wiremock::{Mock, MockServer, ResponseTemplate};

	use super::extract_tests::{tar_gz, tar_xz, tar_zst, zip_bytes};
	use super::*;
	use crate::backend::_fixtures::{gh_identity, gh_lock, http, progress_events};
	use crate::tools::lock::GithubAsset;

	fn _locked(full_name: &str, url: String, size: u64, format: ArchiveFormat, integrity: &str) -> LockedTool {
		let asset = GithubAsset {
			targets: vec![LockTarget::X86_64LinuxGnu],
			url,
			size,
			format,
			integrity: integrity.to_owned(),
		};
		let mut locked = gh_lock(gh_identity(full_name, "1.0.0"), "v1.0.0");
		locked.assets = vec![asset];
		locked.into()
	}

	// install_parallel ignores the lock path so every entry shares one
	fn _tools(locked: &[LockedTool]) -> Vec<(&'static PathBuf, &LockedTool)> {
		static LOCK_PATH: LazyLock<PathBuf> = LazyLock::new(|| PathBuf::from("outpost.lock"));
		locked.iter().map(|tool| (&*LOCK_PATH, tool)).collect()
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
		let (progress, events) = progress_events();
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
		let (progress, events) = progress_events();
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
	use std::sync::Mutex;

	use wiremock::matchers::{method, path};
	use wiremock::{Mock, MockServer, ResponseTemplate};

	use super::*;
	use crate::backend::_fixtures::http;

	async fn _serve(body: Vec<u8>, status: u16) -> MockServer {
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
		let server = _serve(b"payload".to_vec(), 200).await;
		let dir = tempfile::tempdir().unwrap();
		let url = format!("{}/asset.tar.gz", server.uri());
		let path = download(&http(), &url, dir.path(), "asset.tar.gz", Some(7), None, &|_, _| {}).await.unwrap();
		assert_eq!(std::fs::read(&path).unwrap(), b"payload");
		assert!(!dir.path().join("asset.tar.gz.part").exists());
	}

	#[tokio::test]
	async fn streams_large_body() {
		let body = vec![b'x'; 1024 * 1024];
		let size = body.len() as u64;
		let server = _serve(body, 200).await;
		let dir = tempfile::tempdir().unwrap();
		let url = format!("{}/asset.tar.gz", server.uri());
		let path = download(&http(), &url, dir.path(), "asset.tar.gz", Some(size), None, &|_, _| {}).await.unwrap();
		assert_eq!(std::fs::read(&path).unwrap().len() as u64, size);
	}

	#[tokio::test]
	async fn reports_response_size() {
		let server = _serve(b"payload".to_vec(), 200).await;
		let dir = tempfile::tempdir().unwrap();
		let url = format!("{}/asset.tar.gz", server.uri());
		let totals = Mutex::new(Vec::new());
		let progress = |_, total| totals.lock().unwrap().push(total);
		download(&http(), &url, dir.path(), "asset.tar.gz", None, None, &progress).await.unwrap();
		let totals = totals.into_inner().unwrap();
		// the size is unknown until the server responds
		assert_eq!(totals[0], 0);
		assert!(totals[1..].iter().all(|total| *total == 7), "{totals:?}");
	}

	#[tokio::test]
	async fn verifies_known_size() {
		let server = _serve(b"payload".to_vec(), 200).await;
		let dir = tempfile::tempdir().unwrap();
		let url = format!("{}/asset.tar.gz", server.uri());
		let error = download(&http(), &url, dir.path(), "asset.tar.gz", Some(1), None, &|_, _| {})
			.await
			.unwrap_err();
		assert!(error.to_string().contains("size mismatch"), "{error}");
		assert!(!dir.path().join("asset.tar.gz").exists());
		assert!(dir.path().join("asset.tar.gz.part").exists());
		let path = download(&http(), &url, dir.path(), "asset.tar.gz", None, None, &|_, _| {}).await.unwrap();
		assert_eq!(std::fs::read(&path).unwrap(), b"payload");
	}

	#[tokio::test]
	async fn propagates_http_status() {
		let server = _serve(Vec::new(), 404).await;
		let dir = tempfile::tempdir().unwrap();
		let url = format!("{}/asset.tar.gz", server.uri());
		let error = download(&http(), &url, dir.path(), "asset.tar.gz", Some(7), None, &|_, _| {}).await.is_err();
		assert!(error);
		assert!(!dir.path().join("asset.tar.gz").exists());
		assert!(!dir.path().join("asset.tar.gz.part").exists());
	}

	#[tokio::test]
	async fn verifies_known_checksum() {
		let server = _serve(b"payload".to_vec(), 200).await;
		let dir = tempfile::tempdir().unwrap();
		let progress: ArchiveProgressFn = Arc::new(|_| {});
		let hex = |digest: &[u8]| -> String { digest.iter().map(|byte| format!("{byte:02x}")).collect() };
		let cases = [("sha256", hex(&Sha256::digest(b"payload"))), ("sha512", hex(&Sha512::digest(b"payload")))];
		for (algorithm, checksum) in cases {
			let mut asset = ResolvedAsset {
				url: format!("{}/asset.tar.gz", server.uri()),
				size: Some(7),
				format: ArchiveFormat::TarGz,
				integrity: format!("{algorithm}:{checksum}"),
				strip_wrappers: true,
				files: None,
			};
			let path = _download_asset(&http(), &asset, dir.path(), "asset.tar.gz", 0, &progress).await.unwrap();
			assert_eq!(std::fs::read(&path).unwrap(), b"payload");
			asset.integrity = format!("{algorithm}:{}", "0".repeat(checksum.len()));
			let error = _download_asset(&http(), &asset, dir.path(), "asset.tar.gz", 0, &progress).await.unwrap_err();
			assert!(error.to_string().contains(&format!("{algorithm} mismatch")), "{error}");
		}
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
	fn extracts_executables() {
		let mut gz = GzEncoder::new(Vec::new(), Compression::default());
		gz.write_all(b"binary").unwrap();
		let mut xz = XzEncoder::new(Vec::new(), 6);
		xz.write_all(b"binary").unwrap();
		let mut zst = ZstdEncoder::new(Vec::new(), 0).unwrap();
		zst.write_all(b"binary").unwrap();
		let files = BTreeMap::from([("tool".to_owned(), "tool".to_owned()), ("toolx".to_owned(), "tool".to_owned())]);
		// two streams in one file are read to the end
		let cases = [
			(ArchiveFormat::Raw, b"binary".to_vec(), "binary"),
			(ArchiveFormat::Gz, gz.finish().unwrap().repeat(2), "binarybinary"),
			(ArchiveFormat::Xz, xz.finish().unwrap().repeat(2), "binarybinary"),
			(ArchiveFormat::Zst, zst.finish().unwrap().repeat(2), "binarybinary"),
		];
		for (format, body, expected) in cases {
			let dir = tempfile::tempdir().unwrap();
			let archive = dir.path().join("download");
			std::fs::write(&archive, body).unwrap();
			let dest = dir.path().join("tools/owner_repo/1.0.0");
			// a download without a file name fails
			assert!(extract(&archive, &dest, &format, None, false, &|_| {}).is_err(), "{format:?}");
			extract(&archive, &dest, &format, Some(&files), false, &|_| {}).unwrap();
			assert_eq!(std::fs::read_to_string(dest.join("tool")).unwrap(), expected, "{format:?}");
			assert_eq!(std::fs::read_to_string(dest.join("toolx")).unwrap(), expected, "{format:?}");
			assert!(!dir.path().join("download.tmp").exists());
			#[cfg(unix)]
			{
				use std::os::unix::fs::PermissionsExt;
				assert_eq!(std::fs::metadata(dest.join("tool")).unwrap().permissions().mode() & 0o111, 0o111, "{format:?}");
			}
		}
	}

	#[test]
	fn extracts_tar() {
		let dir = tempfile::tempdir().unwrap();
		let archive = dir.path().join("tool.tar");
		std::fs::write(&archive, tar(Vec::new(), &[("tool-1.0.0/example-tool", b"binary")])).unwrap();
		let dest = dir.path().join("tools/owner_repo/1.0.0");
		extract(&archive, &dest, &ArchiveFormat::Tar, None, true, &|_| {}).unwrap();
		assert_eq!(std::fs::read(dest.join("example-tool")).unwrap(), b"binary");
		assert!(!dir.path().join("tool.tar.tmp").exists());
	}

	#[test]
	fn extracts_tar_gz() {
		let dir = tempfile::tempdir().unwrap();
		let archive = dir.path().join("tool.tar.gz");
		std::fs::write(&archive, tar_gz(&[("tool-1.0.0/example-tool", b"binary")])).unwrap();
		let dest = dir.path().join("tools/owner_repo/1.0.0");
		extract(&archive, &dest, &ArchiveFormat::TarGz, None, true, &|_| {}).unwrap();
		assert_eq!(std::fs::read(dest.join("example-tool")).unwrap(), b"binary");
		assert!(!dir.path().join("tool.tar.gz.tmp").exists());
	}

	#[test]
	fn extracts_tar_xz() {
		let dir = tempfile::tempdir().unwrap();
		let archive = dir.path().join("tool.tar.xz");
		std::fs::write(&archive, tar_xz(&[("tool-1.0.0/example-tool", b"binary")])).unwrap();
		let dest = dir.path().join("tools/owner_repo/1.0.0");
		extract(&archive, &dest, &ArchiveFormat::TarXz, None, true, &|_| {}).unwrap();
		assert_eq!(std::fs::read(dest.join("example-tool")).unwrap(), b"binary");
		assert!(!dir.path().join("tool.tar.xz.tmp").exists());
	}

	#[test]
	fn extracts_tar_zst() {
		let dir = tempfile::tempdir().unwrap();
		let archive = dir.path().join("tool.tar.zst");
		std::fs::write(&archive, tar_zst(&[("tool-1.0.0/example-tool", b"binary")])).unwrap();
		let dest = dir.path().join("tools/owner_repo/1.0.0");
		extract(&archive, &dest, &ArchiveFormat::TarZst, None, true, &|_| {}).unwrap();
		assert_eq!(std::fs::read(dest.join("example-tool")).unwrap(), b"binary");
		assert!(!dir.path().join("tool.tar.zst.tmp").exists());
	}

	#[test]
	fn extracts_zip() {
		let dir = tempfile::tempdir().unwrap();
		let archive = dir.path().join("tool.zip");
		std::fs::write(&archive, zip_bytes(&[("tool-1.0.0/tool.exe", b"binary")])).unwrap();
		let dest = dir.path().join("tools/owner_repo/1.0.0");
		extract(&archive, &dest, &ArchiveFormat::Zip, None, true, &|_| {}).unwrap();
		assert_eq!(std::fs::read(dest.join("tool.exe")).unwrap(), b"binary");
		assert!(!dir.path().join("tool.zip.tmp").exists());
	}

	#[test]
	fn extracts_every_stream() {
		let body = tar(Vec::new(), &[("first", b"one"), ("second", b"two")]);
		// a tar stores each file as a 512 byte header and its content padded to 512 bytes
		let (first, second) = body.split_at(1024);
		let gz = |part: &[u8]| {
			let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
			encoder.write_all(part).unwrap();
			encoder.finish().unwrap()
		};
		let xz = |part: &[u8]| {
			let mut encoder = XzEncoder::new(Vec::new(), 6);
			encoder.write_all(part).unwrap();
			encoder.finish().unwrap()
		};
		let zst = |part: &[u8]| zstd::encode_all(part, 0).unwrap();
		let cases = [
			(ArchiveFormat::TarGz, [gz(first), gz(second)].concat()),
			(ArchiveFormat::TarXz, [xz(first), xz(second)].concat()),
			(ArchiveFormat::TarZst, [zst(first), zst(second)].concat()),
		];
		for (format, body) in cases {
			let dir = tempfile::tempdir().unwrap();
			let archive = dir.path().join("download");
			std::fs::write(&archive, body).unwrap();
			let dest = dir.path().join("tools/owner_repo/1.0.0");
			extract(&archive, &dest, &format, None, true, &|_| {}).unwrap();
			assert_eq!(std::fs::read(dest.join("first")).unwrap(), b"one", "{format:?}");
			assert_eq!(std::fs::read(dest.join("second")).unwrap(), b"two", "{format:?}");
		}
	}

	#[test]
	fn keeps_single_top_level_file() {
		let dir = tempfile::tempdir().unwrap();
		let archive = dir.path().join("tool.tar.gz");
		std::fs::write(&archive, tar_gz(&[("tool", b"binary")])).unwrap();
		let dest = dir.path().join("tools/owner_repo/1.0.0");
		extract(&archive, &dest, &ArchiveFormat::TarGz, None, true, &|_| {}).unwrap();
		assert_eq!(std::fs::read(dest.join("tool")).unwrap(), b"binary");
		assert!(!dir.path().join("tool.tar.gz.tmp").exists());
	}

	#[test]
	fn keeps_multiple_top_level_entries() {
		let dir = tempfile::tempdir().unwrap();
		let archive = dir.path().join("tool.tar.gz");
		std::fs::write(&archive, tar_gz(&[("bin/tool", b"binary"), ("LICENSE", b"license")])).unwrap();
		let dest = dir.path().join("tools/owner_repo/1.0.0");
		extract(&archive, &dest, &ArchiveFormat::TarGz, None, true, &|_| {}).unwrap();
		assert_eq!(std::fs::read(dest.join("bin/tool")).unwrap(), b"binary");
		assert_eq!(std::fs::read(dest.join("LICENSE")).unwrap(), b"license");
	}

	#[test]
	fn strips_nested_wrapper_directories() {
		let dir = tempfile::tempdir().unwrap();
		let archive = dir.path().join("tool.tar.gz");
		std::fs::write(&archive, tar_gz(&[("path/to/tool", b"binary")])).unwrap();
		let dest = dir.path().join("tools/owner_repo/1.0.0");
		extract(&archive, &dest, &ArchiveFormat::TarGz, None, true, &|_| {}).unwrap();
		assert_eq!(std::fs::read(dest.join("tool")).unwrap(), b"binary");
		assert!(!dir.path().join("tool.tar.gz.tmp").exists());
	}

	#[test]
	fn strips_wrapper_with_same_name_as_child() {
		let dir = tempfile::tempdir().unwrap();
		let archive = dir.path().join("tool.tar.gz");
		std::fs::write(&archive, tar_gz(&[("tool/tool", b"binary")])).unwrap();
		let dest = dir.path().join("tools/owner_repo/1.0.0");
		extract(&archive, &dest, &ArchiveFormat::TarGz, None, true, &|_| {}).unwrap();
		assert_eq!(std::fs::read(dest.join("tool")).unwrap(), b"binary");
	}

	#[test]
	fn keeps_wrapper_directories() {
		let dir = tempfile::tempdir().unwrap();
		let archive = dir.path().join("tool.tar.gz");
		std::fs::write(&archive, tar_gz(&[("tool-1.0.0/bin/tool", b"binary")])).unwrap();
		let dest = dir.path().join("tools/owner_repo/1.0.0");
		extract(&archive, &dest, &ArchiveFormat::TarGz, None, false, &|_| {}).unwrap();
		assert_eq!(std::fs::read(dest.join("tool-1.0.0/bin/tool")).unwrap(), b"binary");
		assert!(!dir.path().join("tool.tar.gz.tmp").exists());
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
		extract(&archive, &dest, &ArchiveFormat::TarGz, None, true, &|_| {}).unwrap();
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
		assert!(extract(&archive, &dest, &ArchiveFormat::TarGz, None, true, &|_| {}).is_err());
		assert_eq!(std::fs::read(dest.join("keep")).unwrap(), b"old");
	}
}

#[cfg(test)]
mod prepare_files_tests {
	use super::*;

	#[test]
	fn links_commands_to_files() {
		// a command with the name of its file needs no link
		let cases = [("bin/tool", "bin/toolx"), ("bin/tool.exe", "bin/toolx.exe")];
		for (path, link_path) in cases {
			let dir = tempfile::tempdir().unwrap();
			std::fs::create_dir(dir.path().join("bin")).unwrap();
			std::fs::write(dir.path().join(path), b"binary").unwrap();
			let files = BTreeMap::from([("tool".to_owned(), path.to_owned()), ("toolx".to_owned(), path.to_owned())]);
			_prepare_files(dir.path(), &files).unwrap();
			assert_eq!(std::fs::read(dir.path().join(link_path)).unwrap(), b"binary");
			assert_eq!(std::fs::read_dir(dir.path().join("bin")).unwrap().count(), 2);
			#[cfg(unix)]
			{
				use std::os::unix::fs::PermissionsExt;
				assert_eq!(std::fs::metadata(dir.path().join(link_path)).unwrap().permissions().mode() & 0o111, 0o111);
			}
		}
	}

	#[test]
	fn rejects_links_over_other_files() {
		let dir = tempfile::tempdir().unwrap();
		std::fs::write(dir.path().join("tool"), b"other").unwrap();
		std::fs::write(dir.path().join("tool-v1"), b"binary").unwrap();
		let files = BTreeMap::from([("tool".to_owned(), "tool-v1".to_owned())]);
		let error = _prepare_files(dir.path(), &files).unwrap_err();
		assert!(error.to_string().starts_with("failed to link command 'tool' to 'tool-v1'"), "{error}");
		assert_eq!(std::fs::read(dir.path().join("tool")).unwrap(), b"other");
	}

	#[test]
	fn rejects_missing_files() {
		let dir = tempfile::tempdir().unwrap();
		let files = BTreeMap::from([("tool".to_owned(), "bin/tool".to_owned())]);
		let error = _prepare_files(dir.path(), &files).unwrap_err();
		assert_eq!(error.to_string(), "file 'bin/tool' of command 'tool' is not in the download");
	}
}
