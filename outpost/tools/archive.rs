use std::collections::HashMap;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::Client;
use sha2::digest::DynDigest;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::sync::Semaphore;

use crate::backend::_backend::ArchiveFormat;
use crate::tools::lock::{LockedTool, Locks};
use crate::tools::tool_request::ToolRequestSet;

type Error = Box<dyn std::error::Error + Send + Sync>;
type ResolutionEntry = (ToolRequestSet, ToolResolution);
type GroupFailure = (ToolResolutionSet, Error);

const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

pub(crate) async fn install_parallel(
	resolutions: Vec<ToolResolutionSet>,
	http: Client,
	downloads_dir: &Path,
	tools_dir: &Path,
	progress: ProgressFn,
) -> Result<(Vec<ToolResolutionSet>, Vec<GroupFailure>), Error> {
	let semaphore = Arc::new(Semaphore::new(8));
	let pool = Arc::new(rayon::ThreadPoolBuilder::new().build()?);
	let mut handles = Vec::with_capacity(resolutions.len());
	for (index, res) in resolutions.into_iter().enumerate() {
		let semaphore = Arc::clone(&semaphore);
		let pool = Arc::clone(&pool);
		let http = http.clone();
		let progress = Arc::clone(&progress);
		let downloads_dir = downloads_dir.to_path_buf();
		let tools_dir = tools_dir.to_path_buf();
		handles.push(tokio::spawn(async move {
			let total = res.resolution.size();
			let download_progress = Arc::clone(&progress);
			let on_download = move |written: u64| {
				download_progress(Progress {
					index,
					stage: Stage::Download,
					done: written,
					total,
				});
			};
			// download on the async runtime
			let name = res.install_path.to_string_lossy().replace(['/', '\\'], "_");
			let path = match semaphore.acquire_owned().await {
				Ok(_permit) => {
					let (url, size, checksum) = (res.resolution.url(), res.resolution.size(), res.resolution.checksum());
					if checksum.is_empty() {
						download(&http, url, &downloads_dir, &name, size, None, &on_download).await
					} else {
						let mut hasher = Sha256::new();
						match download(&http, url, &downloads_dir, &name, size, Some(&mut hasher), &on_download).await {
							Ok(path) => {
								let digest: String = hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect();
								if digest.eq_ignore_ascii_case(checksum) {
									Ok(path)
								} else {
									Err(format!("sha256 mismatch for {}: expected {checksum}, got {digest}", path.display()).into())
								}
							}
							Err(error) => Err(error),
						}
					}
				}
				Err(error) => Err(error.into()),
			};
			// the download slot is free before extraction starts
			let path = match path {
				Ok(path) => path,
				Err(error) => return Err((res, error)),
			};
			// extract on the thread pool
			let (sender, receiver) = tokio::sync::oneshot::channel();
			let (format, install_path) = (res.resolution.format().clone(), res.install_path.clone());
			let on_extract = move |read: u64| {
				progress(Progress {
					index,
					stage: Stage::Extract,
					done: read.min(total),
					total,
				});
			};
			pool.spawn(move || {
				let result = extract(&path, &tools_dir.join(install_path), &format, &on_extract);
				// the tool is in place so the archive is no longer needed
				if result.is_ok() {
					let _ = std::fs::remove_file(&path);
				}
				let _ = sender.send(result);
			});
			match receiver.await {
				Ok(Ok(())) => Ok(res),
				Ok(Err(error)) => Err((res, error)),
				Err(_) => Err((res, "extraction task stopped".into())),
			}
		}));
	}
	// results keep spawn order so output stays stable
	let mut installed = Vec::with_capacity(handles.len());
	let mut failures = Vec::new();
	for handle in handles {
		match handle.await? {
			Ok(res) => installed.push(res),
			Err(failure) => failures.push(failure),
		}
	}
	Ok((installed, failures))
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
	let mut response = http.get(url).send().await?.error_for_status()?;
	let mut file = tokio::fs::File::create(&part).await?;
	let (mut written, mut last) = (0u64, Instant::now());
	progress(written);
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

#[derive(Debug, PartialEq)]
pub(crate) enum ToolResolution {
	Github(GithubResolution),
	Java(JavaResolution),
	Node(NodeResolution),
	Python(PythonResolution),
}

impl ToolResolution {
	pub(crate) fn version(&self) -> &str {
		match self {
			Self::Github(resolution) => &resolution.tag_name,
			Self::Java(resolution) => &resolution.version,
			Self::Node(resolution) => &resolution.version,
			Self::Python(resolution) => &resolution.version,
		}
	}

	pub(crate) fn url(&self) -> &str {
		match self {
			Self::Github(resolution) => &resolution.url,
			Self::Java(resolution) => &resolution.url,
			Self::Node(resolution) => &resolution.url,
			Self::Python(resolution) => &resolution.url,
		}
	}

	pub(crate) fn size(&self) -> u64 {
		match self {
			Self::Github(resolution) => resolution.size,
			Self::Java(resolution) => resolution.size,
			Self::Node(resolution) => resolution.size,
			Self::Python(resolution) => resolution.size,
		}
	}

	pub(crate) fn format(&self) -> &ArchiveFormat {
		match self {
			Self::Github(resolution) => &resolution.format,
			Self::Java(resolution) => &resolution.format,
			Self::Node(resolution) => &resolution.format,
			Self::Python(resolution) => &resolution.format,
		}
	}

	pub(crate) fn checksum(&self) -> &str {
		match self {
			Self::Github(resolution) => &resolution.sha256,
			Self::Java(resolution) => &resolution.sha256,
			Self::Node(resolution) => &resolution.sha256,
			Self::Python(resolution) => &resolution.sha256,
		}
	}
}

#[derive(Debug, PartialEq)]
pub(crate) struct GithubResolution {
	pub(crate) tag_name: String,
	pub(crate) url: String,
	pub(crate) size: u64,
	pub(crate) format: ArchiveFormat,
	pub(crate) sha256: String, // empty when the server published no digest
}

#[derive(Debug, PartialEq)]
pub(crate) struct JavaResolution {
	pub(crate) version: String,
	pub(crate) url: String,
	pub(crate) size: u64,
	pub(crate) format: ArchiveFormat,
	pub(crate) sha256: String,
}

#[derive(Debug, PartialEq)]
pub(crate) struct NodeResolution {
	pub(crate) version: String,
	pub(crate) url: String,
	pub(crate) size: u64,
	pub(crate) format: ArchiveFormat,
	pub(crate) sha256: String,
}

#[derive(Debug, PartialEq)]
pub(crate) struct PythonResolution {
	pub(crate) version: String,
	pub(crate) build: String,
	pub(crate) url: String,
	pub(crate) size: u64,
	pub(crate) format: ArchiveFormat,
	pub(crate) sha256: String,
}

pub(crate) struct ToolResolutionSet {
	pub(crate) install_path: PathBuf,
	pub(crate) requests: Vec<ToolRequestSet>,
	pub(crate) resolution: ToolResolution,
}

impl ToolResolutionSet {
	pub(crate) fn from_entries(entries: Vec<ResolutionEntry>, locks: &Locks) -> Result<Vec<Self>, Error> {
		let mut groups: Vec<Self> = Vec::with_capacity(entries.len());
		let mut index_by_install_path: HashMap<PathBuf, usize> = HashMap::with_capacity(entries.len());
		let mut locked_by_install_path: HashMap<PathBuf, Vec<&LockedTool>> = HashMap::new();
		// a path owned in any lock is taken because all locks install into one tools dir
		for locked in locks.iter().flat_map(|(_, lock)| &lock.tools) {
			locked_by_install_path.entry(locked.install_path()).or_default().push(locked);
		}
		for (request_set, resolution) in entries {
			let install_path = request_set.tool.install_path(&resolution);
			// reject paths owned by another tool from an earlier batch
			// 'owner/repo.js' and 'owner/repo-js' sanitize to github_owner_repo_js
			if let Some(owners) = locked_by_install_path.get(install_path.as_path()) {
				for &locked in owners {
					if !request_set.tool.install_prefix_matches_locked(locked) {
						let sources: String = request_set.origins.iter().map(|origin| format!("\n  from {}", origin.display())).collect();
						let (path, incoming, existing) = (install_path.display(), request_set.tool.identity(), locked.identity());
						return Err(format!("install path '{path}' is shared by '{existing}' and '{incoming}'{sources}").into());
					}
					let (tag_name, locked_tag) = (resolution.version(), locked.version());
					if locked_tag != tag_name {
						let sources: String = request_set.origins.iter().map(|origin| format!("\n  from {}", origin.display())).collect();
						let path = install_path.display();
						return Err(format!("install path '{path}' is shared by tags '{tag_name}' and '{locked_tag}'{sources}").into());
					}
				}
			}
			if let Some(&index) = index_by_install_path.get(&install_path) {
				let existing = &groups[index].requests[0].tool;
				// reject paths shared with another tool in this batch
				if !existing.install_prefix_matches(&request_set.tool) {
					let sources = groups[index]._sources(&request_set);
					let (path, existing, incoming) = (install_path.display(), existing.identity(), request_set.tool.identity());
					return Err(format!("install path '{path}' is shared by '{existing}' and '{incoming}'{sources}").into());
				}
				// reject different tags that normalize to the same install path
				let (tag_name, installed_tag) = (resolution.version(), groups[index].resolution.version());
				if installed_tag != tag_name {
					let sources = groups[index]._sources(&request_set);
					let path = install_path.display();
					return Err(format!("install path '{path}' is shared by tags '{tag_name}' and '{installed_tag}'{sources}").into());
				}
				// another request for this tool that resolved to the same tag
				groups[index].requests.push(request_set);
			} else {
				index_by_install_path.insert(install_path.clone(), groups.len());
				groups.push(Self {
					install_path,
					requests: vec![request_set],
					resolution,
				});
			}
		}
		Ok(groups)
	}

	fn _sources(&self, request_set: &ToolRequestSet) -> String {
		// include the incoming request, which is not in the group yet
		self
			.requests
			.iter()
			.chain(std::iter::once(request_set))
			.flat_map(|request_set| &request_set.origins)
			.map(|origin| format!("\n  from {}", origin.display()))
			.collect()
	}
}

pub(crate) type ProgressFn = Arc<dyn Fn(Progress) + Send + Sync>;

pub(crate) struct Progress {
	pub(crate) index: usize,
	pub(crate) stage: Stage,
	pub(crate) done: u64,
	pub(crate) total: u64,
}

pub(crate) enum Stage {
	Download,
	Extract,
}

#[cfg(test)]
mod install_parallel_tests {
	use std::path::Path;
	use std::sync::{Arc, Mutex};
	use std::time::Duration;

	use wiremock::matchers::{method, path};
	use wiremock::{Mock, MockServer, ResponseTemplate};

	use super::extract_tests::{tar_gz, tar_xz, tar_zst, zip_bytes};
	use super::*;
	use crate::tools::tool_request::{GithubRequest, RequestedTool};
	use crate::tools::version::Version;

	fn http() -> Client {
		Client::builder().user_agent(concat!("outpost/", env!("CARGO_PKG_VERSION"))).build().unwrap()
	}

	fn _request(full_name: &str, version: &str) -> ToolRequestSet {
		ToolRequestSet {
			origins: Vec::new(),
			lock_paths: vec![PathBuf::from("outpost.lock")],
			tool: RequestedTool::Github(GithubRequest {
				api_url: String::new(),
				full_name: full_name.to_owned(),
				lane: String::new(),
				version: Version::parse(version),
				search_paths: vec![PathBuf::new()],
				exposed: None,
				rename_shims: None,
			}),
		}
	}

	fn _resolution(tag_name: &str, url: String, size: u64, format: ArchiveFormat, checksum: &str) -> ToolResolution {
		ToolResolution::Github(GithubResolution {
			tag_name: tag_name.to_owned(),
			url,
			size,
			format,
			sha256: checksum.to_owned(),
		})
	}

	fn _progress_events() -> (ProgressFn, Arc<Mutex<Vec<Progress>>>) {
		let events = Arc::new(Mutex::new(Vec::new()));
		let progress: ProgressFn = {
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
		let entries = vec![
			(_request("owner/fast", "1.0.0"), _resolution("v1.0.0", fast_url, fast.len() as u64, ArchiveFormat::TarGz, "")),
			(_request("owner/slow", "1.0.0"), _resolution("v1.0.0", slow_url, slow.len() as u64, ArchiveFormat::TarGz, "")),
		];
		let groups = ToolResolutionSet::from_entries(entries, &Locks::default()).unwrap();
		let dir = tempfile::tempdir().unwrap();
		let downloads = dir.path().join("downloads");
		let tools = dir.path().join("tools");
		std::fs::create_dir_all(&downloads).unwrap();
		std::fs::create_dir_all(&tools).unwrap();
		let (progress, events) = _progress_events();
		let (installed, failures) = install_parallel(groups, http(), &downloads, &tools, progress).await.unwrap();
		assert!(failures.is_empty());
		assert_eq!(installed.len(), 2);
		assert_eq!(std::fs::read(tools.join("github_owner_fast/1.0.0/tool")).unwrap(), b"fast");
		assert_eq!(std::fs::read(tools.join("github_owner_slow/1.0.0/tool")).unwrap(), b"slow");
		let events = events.lock().unwrap();
		let fast_extract_done = events
			.iter()
			.position(|event| event.index == 0 && matches!(&event.stage, Stage::Extract) && event.done == event.total)
			.expect("fast extraction never completed");
		let slow_download_done = events
			.iter()
			.position(|event| event.index == 1 && matches!(&event.stage, Stage::Download) && event.done == event.total)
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
		let entries = vec![
			(_request("owner/tar-gz", "1.0.0"), _resolution("v1.0.0", tar_gz_url, tar_gz_body.len() as u64, ArchiveFormat::TarGz, "")),
			(_request("owner/tar-xz", "1.0.0"), _resolution("v1.0.0", tar_xz_url, tar_xz_body.len() as u64, ArchiveFormat::TarXz, "")),
			(_request("owner/tar-zst", "1.0.0"), _resolution("v1.0.0", tar_zst_url, tar_zst_body.len() as u64, ArchiveFormat::TarZst, "")),
			(_request("owner/zip", "1.0.0"), _resolution("v1.0.0", zip_url, zip_body.len() as u64, ArchiveFormat::Zip, "")),
		];
		let groups = ToolResolutionSet::from_entries(entries, &Locks::default()).unwrap();
		let dir = tempfile::tempdir().unwrap();
		let downloads = dir.path().join("downloads");
		let tools = dir.path().join("tools");
		std::fs::create_dir_all(&downloads).unwrap();
		std::fs::create_dir_all(&tools).unwrap();
		let progress: ProgressFn = Arc::new(|_| {});
		let (installed, failures) = install_parallel(groups, http(), &downloads, &tools, progress).await.unwrap();
		assert!(failures.is_empty());
		assert_eq!(installed.len(), 4);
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
		let entries = vec![
			(_request("owner/good", "1.0.0"), _resolution("v1.0.0", good_url.clone(), good.len() as u64, ArchiveFormat::TarGz, &good_checksum)),
			(_request("owner/tampered", "1.0.0"), _resolution("v1.0.0", good_url, good.len() as u64, ArchiveFormat::TarGz, &"0".repeat(64))),
			(_request("owner/missing", "1.0.0"), _resolution("v1.0.0", missing_url, 4, ArchiveFormat::TarGz, "")),
			(_request("owner/corrupt", "1.0.0"), _resolution("v1.0.0", corrupt_url, corrupt.len() as u64, ArchiveFormat::TarGz, "")),
		];
		let groups = ToolResolutionSet::from_entries(entries, &Locks::default()).unwrap();
		let dir = tempfile::tempdir().unwrap();
		let downloads = dir.path().join("downloads");
		let tools = dir.path().join("tools");
		std::fs::create_dir_all(&downloads).unwrap();
		std::fs::create_dir_all(&tools).unwrap();
		let progress: ProgressFn = Arc::new(|_| {});
		let (installed, failures) = install_parallel(groups, http(), &downloads, &tools, progress).await.unwrap();
		assert_eq!(installed.len(), 1);
		assert_eq!(failures.len(), 3);
		assert_eq!(std::fs::read(tools.join("github_owner_good/1.0.0/tool")).unwrap(), b"good");
		assert!(!tools.join("github_owner_tampered/1.0.0").exists());
		assert!(!tools.join("github_owner_missing/1.0.0").exists());
		assert!(!tools.join("github_owner_corrupt/1.0.0").exists());
		// successful extractions delete their archive and failed ones keep it
		assert!(!downloads.join("github_owner_good_1.0.0").exists());
		assert!(downloads.join("github_owner_tampered_1.0.0").exists());
		assert!(downloads.join("github_owner_corrupt_1.0.0").exists());
		let failed: Vec<&Path> = failures.iter().map(|(group, _)| group.install_path.as_path()).collect();
		assert!(failed.contains(&Path::new("github_owner_tampered/1.0.0")));
		assert!(failed.contains(&Path::new("github_owner_missing/1.0.0")));
		assert!(failed.contains(&Path::new("github_owner_corrupt/1.0.0")));
		// a checksum mismatch fails before extraction
		let tampered = failures
			.iter()
			.find(|(group, _)| group.install_path == Path::new("github_owner_tampered/1.0.0"));
		assert!(tampered.unwrap().1.to_string().contains("sha256 mismatch"));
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
		let entries = vec![
			(_request("owner/first", "1.0.0"), _resolution("v1.0.0", first_url, body.len() as u64, ArchiveFormat::TarGz, "")),
			(_request("owner/second", "1.0.0"), _resolution("v1.0.0", second_url, body.len() as u64, ArchiveFormat::TarGz, "")),
		];
		let groups = ToolResolutionSet::from_entries(entries, &Locks::default()).unwrap();
		let dir = tempfile::tempdir().unwrap();
		let downloads = dir.path().join("downloads");
		let tools = dir.path().join("tools");
		std::fs::create_dir_all(&downloads).unwrap();
		std::fs::create_dir_all(&tools).unwrap();
		let (progress, events) = _progress_events();
		let (installed, failures) = install_parallel(groups, http(), &downloads, &tools, progress).await.unwrap();
		assert!(failures.is_empty());
		assert_eq!(installed.len(), 2);
		assert_eq!(std::fs::read(tools.join("github_owner_first/1.0.0/tool")).unwrap(), b"binary");
		assert_eq!(std::fs::read(tools.join("github_owner_second/1.0.0/tool")).unwrap(), b"binary");
		let events = events.lock().unwrap();
		for index in 0..2 {
			let download: Vec<_> = events
				.iter()
				.filter(|event| event.index == index && matches!(&event.stage, Stage::Download))
				.collect();
			let extract: Vec<_> = events
				.iter()
				.filter(|event| event.index == index && matches!(&event.stage, Stage::Extract))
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
				.rposition(|event| event.index == index && matches!(&event.stage, Stage::Download))
				.unwrap();
			let first_extract = events
				.iter()
				.position(|event| event.index == index && matches!(&event.stage, Stage::Extract))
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

#[cfg(test)]
mod resolution_group_tests {
	use std::collections::BTreeMap;

	use super::*;
	use crate::tools::lock::{GithubLock, Lock};
	use crate::tools::tool_request::{GithubRequest, RequestedTool};
	use crate::tools::version::Version;

	fn _request(origin: &str, full_name: &str, version: &str) -> ToolRequestSet {
		ToolRequestSet {
			origins: vec![PathBuf::from(origin)],
			lock_paths: vec![PathBuf::from("outpost.lock")],
			tool: RequestedTool::Github(GithubRequest {
				api_url: String::new(),
				full_name: full_name.to_owned(),
				lane: String::new(),
				version: Version::parse(version),
				search_paths: vec![PathBuf::new()],
				exposed: None,
				rename_shims: None,
			}),
		}
	}

	fn _resolution(tag_name: &str) -> ToolResolution {
		ToolResolution::Github(GithubResolution {
			tag_name: tag_name.to_owned(),
			url: String::new(),
			size: 0,
			format: ArchiveFormat::TarGz,
			sha256: String::new(),
		})
	}

	fn _locks(full_name: &str, requested: &str, tag_name: &str) -> Locks {
		let lock = Lock {
			version: 1,
			tools: vec![LockedTool::Github(GithubLock {
				api_url: String::new(),
				full_name: full_name.to_owned(),
				lane: String::new(),
				requested: Version::parse(requested),
				tag_name: tag_name.to_owned(),
				assets: Vec::new(),
			})],
		};
		Locks::new(BTreeMap::from([(PathBuf::from("outpost.lock"), lock)]))
	}

	#[test]
	fn groups_requests_by_install_path() {
		let entries = vec![
			(_request("/a/outpost.toml", "owner/repo", "latest"), _resolution("v1.0.0")),
			(_request("/b/outpost.toml", "owner/repo", "1.0.0"), _resolution("v1.0.0")),
		];
		let groups = ToolResolutionSet::from_entries(entries, &Locks::default()).unwrap();
		assert_eq!(groups.len(), 1);
		assert_eq!(groups[0].install_path, PathBuf::from("github_owner_repo/1.0.0"));
		assert_eq!(groups[0].requests.len(), 2);
	}

	#[test]
	fn rejects_locked_install_path_collisions() {
		let locks = _locks("owner/repo.js", "1.0.0", "v1.0.0");
		let entries = vec![(_request("/b/outpost.toml", "owner/repo-js", "1.0.0"), _resolution("v1.0.0"))];
		let error = ToolResolutionSet::from_entries(entries, &locks).err().unwrap();
		assert!(error.to_string().contains("shared by"), "{error}");
		assert!(error.to_string().contains("owner/repo-js"), "{error}");
		assert!(error.to_string().contains("owner/repo.js"), "{error}");
	}

	#[test]
	fn rejects_locked_tag_collisions() {
		let locks = _locks("owner/repo", "latest", "v1.0.0");
		let entries = vec![(_request("/b/outpost.toml", "owner/repo", "1.0.0"), _resolution("1.0.0"))];
		let error = ToolResolutionSet::from_entries(entries, &locks).err().unwrap();
		assert!(error.to_string().contains("shared by tags '1.0.0' and 'v1.0.0'"), "{error}");
		assert!(error.to_string().contains("\n  from /b/outpost.toml"), "{error}");
	}

	#[test]
	fn rejects_install_path_collisions() {
		let entries = vec![
			(_request("/a/outpost.toml", "owner/repo.js", "1.0.0"), _resolution("v1.0.0")),
			(_request("/b/outpost.toml", "owner/repo-js", "1.0.0"), _resolution("v1.0.0")),
		];
		let error = ToolResolutionSet::from_entries(entries, &Locks::default()).err().unwrap();
		assert!(error.to_string().contains("shared by"), "{error}");
		assert!(error.to_string().contains("owner/repo.js"), "{error}");
		assert!(error.to_string().contains("owner/repo-js"), "{error}");
		assert!(error.to_string().contains("\n  from /a/outpost.toml"), "{error}");
		assert!(error.to_string().contains("\n  from /b/outpost.toml"), "{error}");
	}

	#[test]
	fn rejects_tag_collisions() {
		let entries = vec![
			(_request("/a/outpost.toml", "owner/repo", "1.0.0"), _resolution("v1.0.0")),
			(_request("/b/outpost.toml", "owner/repo", "1.0.0"), _resolution("1.0.0")),
		];
		let error = ToolResolutionSet::from_entries(entries, &Locks::default()).err().unwrap();
		assert!(error.to_string().contains("shared by tags"), "{error}");
		assert!(error.to_string().contains("\n  from /a/outpost.toml"), "{error}");
		assert!(error.to_string().contains("\n  from /b/outpost.toml"), "{error}");
	}
}
