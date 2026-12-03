use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use reqwest::Client;
use tokio::sync::Semaphore;

use crate::backend::github::{GithubBackend, GithubOptions};
use crate::backend::java::{JavaBackend, TemurinOptions};
use crate::backend::node::{NodeBackend, NodeOptions};
use crate::backend::python::{self, PythonBackend, PythonOptions};
use crate::config::{loader, locate, state};
use crate::tools::archive::{self, ToolResolution, ToolResolutionSet};
use crate::tools::catalog::Catalog;
use crate::tools::lock::{self, GithubLock, Identity, JavaLock, Lock, LockTarget, LockedAsset, LockedTool, NodeLock, PythonLock};
use crate::tools::resolution_cache::{ResolutionCache, ResolutionCacheError};
use crate::tools::shims;
use crate::tools::tool_request::{self, RequestedTool, ToolRequestSet};
use crate::ui::{progress, progress_list};

type Error = Box<dyn std::error::Error + Send + Sync>;
type ResolutionEntry = (ToolRequestSet, ToolResolution);
type ResolutionFailure = (ToolRequestSet, Error);

pub(crate) fn install() -> Result<(), Error> {
	let cwd = std::env::current_dir()?;
	let paths = locate::locate(&cwd)?;
	let data_dir = paths.data_dir.as_deref().ok_or("no data directory")?;
	let downloads_dir = paths.downloads_dir.as_deref().ok_or("no downloads directory")?;
	let tools_dir = paths.tools_dir.as_deref().ok_or("no tools directory")?;
	let target = LockTarget::current()?;
	std::fs::create_dir_all(data_dir)?;
	std::fs::create_dir_all(downloads_dir)?;
	std::fs::create_dir_all(tools_dir)?;
	let _install_lock = lock::acquire(data_dir)?;
	let (mut state, text) = state::read(data_dir)?;
	let configs = loader::load(&paths, &state.registered_paths)?;
	let requests = tool_request::requests(&configs)?;
	// one set per identity so each tool resolves once
	let request_sets = ToolRequestSet::from_requests(&requests);
	let mut lock = lock::read(data_dir)?;
	let locked_by_identity: HashMap<Identity, &LockedTool> = lock.tools.iter().map(|tool| (tool.identity(), tool)).collect();
	// install tools that have no lock row or are missing from disk
	let missing = _unsatisfied_by_lock(request_sets, &locked_by_identity, tools_dir);
	if missing.is_empty() {
		// persist the project registration even when nothing needs installing
		state::register_config(&mut state, &paths.system, &paths.project);
		state::write(data_dir, &state, text.as_deref())?;
		return Ok(());
	}
	let (resolved, unresolved) = _resolve_from_lock(missing, &locked_by_identity, target);
	let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
	let http = Client::builder().user_agent(concat!("outpost/", env!("CARGO_PKG_VERSION"))).build()?;
	let (list, sink) = _progress_list(&unresolved);
	let (mut resolutions, resolve_err, flush_err) = runtime.block_on(resolve_parallel(unresolved, http.clone(), data_dir, sink))?;
	drop(list);
	// print after the progress clears so a redraw cannot erase the warning
	if let Some(error) = flush_err {
		eprintln!("warning: {error}");
	}
	resolutions.extend(resolved);
	// group resolutions by artifact so each tool downloads once
	let resolutions = ToolResolutionSet::from_entries(resolutions, &lock)?;
	let (bar, sink) = _progress_bar(&resolutions);
	let (installed, install_err) = runtime.block_on(archive::install_parallel(resolutions, http, downloads_dir, tools_dir, sink))?;
	drop(bar);
	drop(runtime);
	_update_lock_entries(&mut lock, &installed, target);
	lock::write(data_dir, &lock)?;
	// refresh binaries and shims for the newly installed tools
	state::register_config(&mut state, &paths.system, &paths.project);
	let catalog = Catalog::new(&lock, &requests);
	let installations = catalog.installations_by_path();
	shims::index_installed_binaries(&mut state, tools_dir, installations, &installed)?;
	let index_err = shims::index_shims(&mut state, installations).err();
	state::write(data_dir, &state, text.as_deref())?;
	let generate_err: Option<Error> = paths
		.shims_dir
		.as_deref()
		.ok_or_else(|| Error::from("no shims directory"))
		.and_then(|dir| shims::generate(&state, dir).map_err(Error::from))
		.err();
	for resolution_set in &installed {
		let install_dir = tools_dir.join(&resolution_set.install_path);
		let version = resolution_set.resolution.version();
		match &resolution_set.requests[0].tool {
			RequestedTool::Github(req) => println!("github:{} {version} {}", req.full_name, install_dir.display()),
			RequestedTool::Java(req) => println!("core:java {}-{version} {}", req.distribution, install_dir.display()),
			RequestedTool::Node(_) => println!("core:node {version} {}", install_dir.display()),
			RequestedTool::Python(req) => println!("core:{} {version} {}", python::full_name(req.variant), install_dir.display()),
		}
	}
	let failures = resolve_err
		.into_iter()
		.map(|(request, error)| (vec![request], error))
		.chain(install_err.into_iter().map(|(resolution_set, error)| (resolution_set.requests, error)))
		.collect::<Vec<_>>();
	for (requests, error) in &failures {
		for request in requests {
			match &request.tool {
				RequestedTool::Github(req) => {
					eprintln!("github:{} {}: {error}", req.full_name, req.version.display_with_lane(&req.lane));
				}
				RequestedTool::Java(req) => {
					eprintln!("core:java {}: {error}", req.version.display_with_lane(&format!("{}-", req.distribution)));
				}
				RequestedTool::Node(req) => {
					eprintln!("core:node {}: {error}", req.version);
				}
				RequestedTool::Python(req) => {
					eprintln!("core:{} {}: {error}", python::full_name(req.variant), req.version);
				}
			}
			for origin in &request.origins {
				eprintln!("  from {}", origin.display());
			}
		}
	}
	let failed = failures.iter().map(|(requests, _)| requests.len()).sum::<usize>();
	let mut message = (failed > 0).then(|| format!("failed to install {failed} tool(s)"));
	// conflicts surface while indexing
	if let Some(error) = index_err.map(Error::from).or(generate_err) {
		let error = error.to_string();
		match &mut message {
			Some(message) => message.push_str(&format!("\n{error}")),
			None => message = Some(error),
		}
	}
	message.map_or(Ok(()), |message| Err(message.into()))
}

async fn resolve_parallel(
	requests: Vec<ToolRequestSet>,
	http: Client,
	data_dir: &Path,
	progress: ResolveProgressFn,
) -> Result<(Vec<ResolutionEntry>, Vec<ResolutionFailure>, Option<ResolutionCacheError>), Error> {
	let mut resolutions = Vec::with_capacity(requests.len());
	let mut cache = ResolutionCache::load(data_dir, &requests);
	let semaphore = Arc::new(Semaphore::new(8));
	let mut handles = Vec::with_capacity(requests.len());
	let github_options = Arc::new(GithubOptions::from_process());
	let java_backend = Arc::new(JavaBackend::new(http.clone(), TemurinOptions::from_process()));
	let node_backend = Arc::new(NodeBackend::new(http.clone(), NodeOptions::from_process()));
	let python_backend = Arc::new(PythonBackend::new(http.clone(), PythonOptions::from_process()));
	for (index, request) in requests.into_iter().enumerate() {
		if let Some(resolution) = cache.get(&request.tool) {
			// a cache hit starts and finishes at once
			progress(ResolveProgress {
				index,
				stage: ResolveStage::Resolve,
				done: false,
			});
			progress(ResolveProgress {
				index,
				stage: ResolveStage::Resolve,
				done: true,
			});
			resolutions.push((request, resolution));
			continue;
		}
		let semaphore = Arc::clone(&semaphore);
		let http = http.clone();
		let github_options = Arc::clone(&github_options);
		let java_backend = Arc::clone(&java_backend);
		let node_backend = Arc::clone(&node_backend);
		let python_backend = Arc::clone(&python_backend);
		let progress = Arc::clone(&progress);
		handles.push(tokio::spawn(async move {
			let permit = semaphore.acquire_owned().await;
			// start on either outcome so every finish has a start
			progress(ResolveProgress {
				index,
				stage: ResolveStage::Resolve,
				done: false,
			});
			let result = match permit {
				Ok(_permit) => match &request.tool {
					RequestedTool::Github(req) => {
						let backend = GithubBackend::new(http, github_options.as_ref().clone().with_api_url(&req.api_url));
						backend.resolve(req).await.map_err(Error::from)
					}
					RequestedTool::Java(req) => java_backend.resolve(req).await.map_err(Error::from),
					RequestedTool::Node(req) => node_backend.resolve(req).await.map_err(Error::from),
					RequestedTool::Python(req) => python_backend.resolve(req).await.map_err(Error::from),
				},
				Err(error) => Err(error.into()),
			};
			progress(ResolveProgress {
				index,
				stage: ResolveStage::Resolve,
				done: true,
			});
			(request, result)
		}));
	}
	let mut failures = Vec::new();
	for handle in handles {
		let (request, result) = handle.await?;
		match result {
			Ok(item) => {
				cache.put(&request.tool, &item);
				resolutions.push((request, item));
			}
			Err(error) => failures.push((request, error)),
		}
	}
	Ok((resolutions, failures, cache.flush().err()))
}

pub(crate) type ResolveProgressFn = Arc<dyn Fn(ResolveProgress) + Send + Sync>;

pub(crate) struct ResolveProgress {
	pub(crate) index: usize,
	pub(crate) stage: ResolveStage,
	pub(crate) done: bool,
}

pub(crate) enum ResolveStage {
	Resolve,
}

fn _progress_list(requests: &[ToolRequestSet]) -> (Arc<progress_list::ProgressList>, ResolveProgressFn) {
	let labels = requests
		.iter()
		.map(|request| match &request.tool {
			RequestedTool::Github(request) => format!("github:{} {}", request.full_name, request.version.display_with_lane(&request.lane)),
			RequestedTool::Java(request) => format!("core:java {}", request.version.display_with_lane(&format!("{}-", request.distribution))),
			RequestedTool::Node(request) => format!("core:node {}", request.version),
			RequestedTool::Python(request) => format!("core:{} {}", python::full_name(request.variant), request.version),
		})
		.collect::<Vec<_>>();
	let list = Arc::new(progress_list::ProgressList::new(labels));
	let sink: ResolveProgressFn = {
		let list = Arc::clone(&list);
		Arc::new(move |event| {
			list.record(progress_list::ProgressEvent {
				index: event.index,
				stage: match event.stage {
					ResolveStage::Resolve => progress_list::Stage::Resolve,
				},
				done: event.done,
			});
		})
	};
	(list, sink)
}

fn _progress_bar(resolutions: &[ToolResolutionSet]) -> (Arc<progress::ProgressBar>, archive::ProgressFn) {
	let labels = resolutions
		.iter()
		.map(|resolution_set| match &resolution_set.requests[0].tool {
			RequestedTool::Github(request) => format!("github:{} {}", request.full_name, resolution_set.resolution.version()),
			RequestedTool::Java(request) => format!("core:java {}-{}", request.distribution, resolution_set.resolution.version()),
			RequestedTool::Node(_) => format!("core:node {}", resolution_set.resolution.version()),
			RequestedTool::Python(request) => format!("core:{} {}", python::full_name(request.variant), resolution_set.resolution.version()),
		})
		.collect::<Vec<_>>();
	let bar = Arc::new(progress::ProgressBar::new(labels));
	let sink: archive::ProgressFn = {
		let bar = Arc::clone(&bar);
		Arc::new(move |event| {
			bar.record(progress::ProgressEvent {
				index: event.index,
				stage: match event.stage {
					archive::Stage::Download => progress::Stage::Download,
					archive::Stage::Extract => progress::Stage::Extract,
				},
				done: event.done,
				total: event.total,
			});
		})
	};
	(bar, sink)
}

fn _unsatisfied_by_lock(mut request_sets: Vec<ToolRequestSet>, locked_by_identity: &HashMap<Identity, &LockedTool>, tools_dir: &Path) -> Vec<ToolRequestSet> {
	// rows sharing an install path check the disk once
	let mut checked: HashMap<PathBuf, bool> = HashMap::with_capacity(request_sets.len());
	request_sets.retain(|set| {
		let install_path = locked_by_identity.get(&set.tool.identity()).map(|tool| tool.install_path());
		!install_path.is_some_and(|path| *checked.entry(path).or_insert_with_key(|path| tools_dir.join(path).exists()))
	});
	request_sets
}

fn _resolve_from_lock(
	request_sets: Vec<ToolRequestSet>,
	locked_by_identity: &HashMap<Identity, &LockedTool>,
	target: LockTarget,
) -> (Vec<ResolutionEntry>, Vec<ToolRequestSet>) {
	let mut resolved = Vec::new();
	let mut unresolved = Vec::new();
	for set in request_sets {
		let resolution = locked_by_identity.get(&set.tool.identity()).and_then(|tool| tool.resolution(target));
		match resolution {
			Some(resolution) => resolved.push((set, resolution)),
			None => unresolved.push(set),
		}
	}
	(resolved, unresolved)
}

fn _update_lock_entries(lock: &mut Lock, installed: &[ToolResolutionSet], target: LockTarget) {
	let row = |res: &ToolResolutionSet, req: &ToolRequestSet| {
		let resolution = &res.resolution;
		let (url, size, format) = (resolution.url().to_owned(), resolution.size(), resolution.format().clone());
		let assets = vec![LockedAsset::new(target, url, size, format, "sha256", resolution.checksum())];
		match &req.tool {
			RequestedTool::Github(req) => LockedTool::Github(GithubLock {
				api_url: req.api_url.clone(),
				full_name: req.full_name.clone(),
				lane: req.lane.clone(),
				requested: req.version.clone(),
				tag_name: res.resolution.version().to_owned(),
				assets,
			}),
			RequestedTool::Java(req) => LockedTool::Java(JavaLock {
				distribution: req.distribution,
				requested: req.version.clone(),
				version: res.resolution.version().to_owned(),
				assets,
			}),
			RequestedTool::Node(req) => LockedTool::Node(NodeLock {
				requested: req.version.clone(),
				version: res.resolution.version().to_owned(),
				assets,
			}),
			RequestedTool::Python(req) => LockedTool::Python(PythonLock {
				variant: req.variant,
				x86_64_level: req.x86_64_level,
				requested: req.version.clone(),
				version: res.resolution.version().to_owned(),
				build: match &res.resolution {
					ToolResolution::Python(resolution) => resolution.build.clone(),
					_ => unreachable!("a python request resolves to a python build"),
				},
				assets,
			}),
		}
	};
	let mut rows = Vec::new();
	for res in installed {
		for req in &res.requests {
			rows.push(row(res, req));
		}
	}
	// a new resolution replaces the whole entry
	let incoming: HashSet<Identity> = rows.iter().map(LockedTool::identity).collect();
	lock.tools.retain(|existing| !incoming.contains(&existing.identity()));
	lock.tools.extend(rows);
}

#[cfg(test)]
mod unsatisfied_tests {
	use std::path::PathBuf;

	use tempfile::TempDir;

	use super::*;
	use crate::backend::_backend::ArchiveFormat;
	use crate::tools::tool_request::{GithubRequest, ToolRequest};
	use crate::tools::version::Version;

	fn _tools_dir(install_paths: &[&str]) -> TempDir {
		let dir = tempfile::tempdir().unwrap();
		for install_path in install_paths {
			std::fs::create_dir_all(dir.path().join(install_path)).unwrap();
		}
		dir
	}

	fn _lock(tools: Vec<LockedTool>) -> Lock {
		Lock { version: 1, tools }
	}

	fn _locked(requested: &str, tag_name: &str, assets: Vec<LockedAsset>) -> LockedTool {
		LockedTool::Github(GithubLock {
			api_url: String::new(),
			full_name: "owner/repo".to_owned(),
			lane: String::new(),
			requested: Version::parse(requested),
			tag_name: tag_name.to_owned(),
			assets,
		})
	}

	fn _request(full_name: &str, lane: &str, version: &str) -> ToolRequest {
		ToolRequest {
			origin: PathBuf::new(),
			tool: RequestedTool::Github(GithubRequest {
				api_url: String::new(),
				full_name: full_name.to_owned(),
				lane: lane.to_owned(),
				version: Version::parse(version),
				search_paths: vec![PathBuf::new()],
				exposed: None,
				rename_shims: None,
			}),
		}
	}

	fn _locked_by_identity(lock: &Lock) -> HashMap<Identity, &LockedTool> {
		lock.tools.iter().map(|tool| (tool.identity(), tool)).collect()
	}

	#[test]
	fn treats_shared_install_path_as_installed() {
		let tools = _tools_dir(&["github_owner_repo/1.0.0"]);
		let lock = _lock(vec![_locked("latest", "v1.0.0", Vec::new()), _locked("1.0.0", "v1.0.0", Vec::new())]);
		let request_sets = ToolRequestSet::from_requests(&[_request("owner/repo", "", "latest"), _request("owner/repo", "", "1.0.0")]);
		assert!(_unsatisfied_by_lock(request_sets, &_locked_by_identity(&lock), tools.path()).is_empty());
	}

	#[test]
	fn treats_tool_with_existing_directory_as_installed() {
		let tools = _tools_dir(&["github_owner_repo/1.2.3"]);
		let lock = _lock(vec![_locked("1.2.3", "v1.2.3", Vec::new())]);
		let request_sets = ToolRequestSet::from_requests(&[_request("owner/repo", "", "1.2.3")]);
		assert!(_unsatisfied_by_lock(request_sets, &_locked_by_identity(&lock), tools.path()).is_empty());
	}

	#[test]
	fn treats_tool_with_missing_directory_as_not_installed() {
		let tools = _tools_dir(&[]);
		let lock = _lock(vec![_locked("1.2.3", "v1.2.3", Vec::new())]);
		let request_sets = ToolRequestSet::from_requests(&[_request("owner/repo", "", "1.2.3")]);
		assert_eq!(_unsatisfied_by_lock(request_sets, &_locked_by_identity(&lock), tools.path()).len(), 1);
	}

	#[test]
	fn treats_different_request_as_not_installed() {
		let tools = _tools_dir(&["github_owner_repo/1.2.3"]);
		let lock = _lock(vec![_locked("1.2.3", "v1.2.3", Vec::new())]);
		let request_sets = ToolRequestSet::from_requests(&[_request("owner/repo", "cli/", "1.2.3"), _request("owner/repo", "", "2.0.0")]);
		assert_eq!(_unsatisfied_by_lock(request_sets, &_locked_by_identity(&lock), tools.path()).len(), 2);
	}

	#[test]
	fn treats_mixed_batch_as_partially_missing() {
		let tools = _tools_dir(&["github_owner_repo/1.2.3"]);
		let lock = _lock(vec![_locked("1.2.3", "v1.2.3", Vec::new())]);
		let request_sets = ToolRequestSet::from_requests(&[_request("owner/repo", "", "1.2.3"), _request("owner/other", "", "2.0.0")]);
		let missing = _unsatisfied_by_lock(request_sets, &_locked_by_identity(&lock), tools.path());
		assert_eq!(missing.len(), 1);
		assert!(matches!(&missing[0].tool, RequestedTool::Github(req) if req.full_name == "owner/other"));
	}

	#[test]
	fn installs_locked_assets_without_resolving() {
		let sha256 = "0".repeat(64);
		let asset = LockedAsset::new(LockTarget::Aarch64Macos, String::new(), 0, ArchiveFormat::TarGz, "sha256", &sha256);
		let lock = _lock(vec![_locked("latest", "v1.0.0", vec![asset])]);
		let missing = ToolRequestSet::from_requests(&[_request("owner/repo", "", "latest"), _request("owner/repo", "", "1.0.0")]);
		let (resolved, unresolved) = _resolve_from_lock(missing.clone(), &_locked_by_identity(&lock), LockTarget::Aarch64Macos);
		// the latest request is pinned with an asset, the exact one has no lock row
		assert_eq!(resolved.len(), 1);
		assert_eq!((resolved[0].1.version(), resolved[0].1.checksum()), ("v1.0.0", sha256.as_str()));
		assert_eq!(unresolved.len(), 1);
		// a target with no locked asset resolves again
		let (resolved, unresolved) = _resolve_from_lock(missing, &_locked_by_identity(&lock), LockTarget::X86_64LinuxGnu);
		assert!(resolved.is_empty());
		assert_eq!(unresolved.len(), 2);
	}
}

#[cfg(test)]
mod resolve_tests {
	use std::path::PathBuf;
	use std::sync::Mutex;

	use serde_json::json;
	use wiremock::matchers::{method, path};
	use wiremock::{Mock, MockServer, ResponseTemplate};

	use super::*;
	use crate::backend::_backend::ArchiveFormat;
	use crate::tools::archive::GithubResolution;
	use crate::tools::tool_request::GithubRequest;
	use crate::tools::version::Version;

	fn http() -> Client {
		Client::builder().user_agent(concat!("outpost/", env!("CARGO_PKG_VERSION"))).build().unwrap()
	}

	fn _request(api_url: &str, full_name: &str) -> ToolRequestSet {
		ToolRequestSet {
			origins: Vec::new(),
			tool: RequestedTool::Github(GithubRequest {
				api_url: api_url.to_owned(),
				full_name: full_name.to_owned(),
				lane: String::new(),
				version: Version::parse("latest"),
				search_paths: vec![PathBuf::new()],
				exposed: None,
				rename_shims: None,
			}),
		}
	}

	fn _resolution(checksum: &str) -> ToolResolution {
		ToolResolution::Github(GithubResolution {
			tag_name: "v1.0.0".to_owned(),
			url: String::new(),
			size: 0,
			format: ArchiveFormat::TarGz,
			sha256: checksum.to_owned(),
		})
	}

	fn _progress_events() -> (ResolveProgressFn, Arc<Mutex<Vec<ResolveProgress>>>) {
		let events = Arc::new(Mutex::new(Vec::new()));
		let progress: ResolveProgressFn = {
			let events = Arc::clone(&events);
			Arc::new(move |event| events.lock().unwrap().push(event))
		};
		(progress, events)
	}

	#[tokio::test]
	async fn reports_start_then_finish_for_every_request() {
		let server = MockServer::start().await;
		let api_url = server.uri();
		let libc = if cfg!(windows) { "msvc" } else { "gnu" };
		let asset = format!("tool-{}-{}-{libc}.tar.gz", std::env::consts::OS, std::env::consts::ARCH);
		let cached_checksum = "aa".repeat(32);
		let fresh_checksum = "bb".repeat(32);
		Mock::given(method("GET"))
			.and(path("/repos/owner/fresh/releases/latest"))
			.respond_with(ResponseTemplate::new(200).set_body_json(json!({
				"tag_name": "v1.0.0",
				"draft": false,
				"prerelease": false,
				"assets": [{
					"name": asset,
					"browser_download_url": format!("{api_url}/download/{asset}"),
					"size": 1,
					"digest": format!("sha256:{fresh_checksum}"),
				}],
			})))
			.mount(&server)
			.await;
		// owner/missing has no mock, so the server answers 404
		let requests = vec![
			_request(&api_url, "owner/cached"),
			_request(&api_url, "owner/fresh"),
			_request(&api_url, "owner/missing"),
		];
		let data_dir = tempfile::tempdir().unwrap();
		// seed the cache so owner/cached never reaches the server
		let mut cache = ResolutionCache::load(data_dir.path(), &requests[..1]);
		cache.put(&requests[0].tool, &_resolution(&cached_checksum));
		cache.flush().unwrap();
		let (progress, events) = _progress_events();
		let (resolutions, failures, flush_err) = resolve_parallel(requests, http(), data_dir.path(), progress).await.unwrap();
		assert_eq!(resolutions.len(), 2);
		assert_eq!(failures.len(), 1);
		assert!(flush_err.is_none());
		let checksum = |full_name: &str| {
			let entry = resolutions
				.iter()
				.find(|(request, _)| matches!(&request.tool, RequestedTool::Github(req) if req.full_name == full_name));
			entry.map(|(_, res)| res.checksum().to_owned())
		};
		// the cached checksum survives a flush and the fresh one drops the digest prefix
		assert_eq!(checksum("owner/cached"), Some(cached_checksum));
		assert_eq!(checksum("owner/fresh"), Some(fresh_checksum));
		let events = events.lock().unwrap().iter().map(|event| (event.index, event.done)).collect::<Vec<_>>();
		// the cache hit reports before any task is spawned
		assert_eq!(events[..2], [(0, false), (0, true)]);
		// every request, including the failed one, starts once and then finishes once
		for index in 0..3 {
			let own = events.iter().filter(|(event_index, _)| *event_index == index).copied().collect::<Vec<_>>();
			assert_eq!(own, [(index, false), (index, true)], "index {index}");
		}
	}
}

#[cfg(test)]
mod tests {
	use std::path::PathBuf;

	use super::*;
	use crate::backend::_backend::ArchiveFormat;
	use crate::tools::archive::GithubResolution;
	use crate::tools::tool_request::GithubRequest;
	use crate::tools::version::Version;

	const TARGET: LockTarget = LockTarget::X86_64LinuxGnu;

	// the resolutions below carry no checksum, so the integrity is empty
	fn _asset(target: LockTarget) -> LockedAsset {
		LockedAsset::new(target, String::new(), 0, ArchiveFormat::TarGz, "sha256", "")
	}

	#[test]
	fn locks_installed_tools() {
		let request = ToolRequestSet {
			origins: Vec::new(),
			tool: RequestedTool::Github(GithubRequest {
				api_url: String::new(),
				full_name: "owner/repo".to_owned(),
				lane: String::new(),
				version: Version::parse("1.0.0"),
				search_paths: vec![PathBuf::new()],
				exposed: None,
				rename_shims: None,
			}),
		};
		let entries = vec![(
			request,
			ToolResolution::Github(GithubResolution {
				tag_name: "v1.2.3".to_owned(),
				url: String::new(),
				size: 0,
				format: ArchiveFormat::TarGz,
				sha256: String::new(),
			}),
		)];
		let resolutions = ToolResolutionSet::from_entries(entries, &Lock::default()).unwrap();
		let mut lock = Lock::default();
		_update_lock_entries(&mut lock, &resolutions, TARGET);
		assert_eq!(resolutions.len(), 1);
		assert_eq!(lock.tools, vec![LockedTool::Github(GithubLock {
			api_url: String::new(),
			full_name: "owner/repo".to_owned(),
			lane: String::new(),
			requested: Version::parse("1.0.0"),
			tag_name: "v1.2.3".to_owned(),
			assets: vec![_asset(TARGET)],
		})]);
	}

	#[test]
	fn locks_newer_tag_replacing_older() {
		let mut lock = Lock::default();
		lock.tools.push(LockedTool::Github(GithubLock {
			api_url: String::new(),
			full_name: "owner/repo".to_owned(),
			lane: String::new(),
			requested: Version::parse("latest"),
			tag_name: "v1.0.0".to_owned(),
			assets: Vec::new(),
		}));
		let request = ToolRequestSet {
			origins: Vec::new(),
			tool: RequestedTool::Github(GithubRequest {
				api_url: String::new(),
				full_name: "owner/repo".to_owned(),
				lane: String::new(),
				version: Version::parse("latest"),
				search_paths: vec![PathBuf::new()],
				exposed: None,
				rename_shims: None,
			}),
		};
		let entries = vec![(
			request,
			ToolResolution::Github(GithubResolution {
				tag_name: "v2.0.0".to_owned(),
				url: String::new(),
				size: 0,
				format: ArchiveFormat::TarGz,
				sha256: String::new(),
			}),
		)];
		let resolutions = ToolResolutionSet::from_entries(entries, &Lock::default()).unwrap();
		_update_lock_entries(&mut lock, &resolutions, TARGET);
		assert_eq!(resolutions.len(), 1);
		assert_eq!(lock.tools, vec![LockedTool::Github(GithubLock {
			api_url: String::new(),
			full_name: "owner/repo".to_owned(),
			lane: String::new(),
			requested: Version::parse("latest"),
			tag_name: "v2.0.0".to_owned(),
			assets: vec![_asset(TARGET)],
		})]);
	}

	#[test]
	fn locks_requests_separately() {
		let mut lock = Lock::default();
		lock.tools.push(LockedTool::Github(GithubLock {
			api_url: String::new(),
			full_name: "owner/repo".to_owned(),
			lane: "cli/".to_owned(),
			requested: Version::parse("1"),
			tag_name: "cli/v1.0.0".to_owned(),
			assets: Vec::new(),
		}));
		let request = ToolRequestSet {
			origins: Vec::new(),
			tool: RequestedTool::Github(GithubRequest {
				api_url: String::new(),
				full_name: "owner/repo".to_owned(),
				lane: String::new(),
				version: Version::parse("1.0.0"),
				search_paths: vec![PathBuf::new()],
				exposed: None,
				rename_shims: None,
			}),
		};
		let entries = vec![(
			request,
			ToolResolution::Github(GithubResolution {
				tag_name: "v1.0.0".to_owned(),
				url: String::new(),
				size: 0,
				format: ArchiveFormat::TarGz,
				sha256: String::new(),
			}),
		)];
		let resolutions = ToolResolutionSet::from_entries(entries, &Lock::default()).unwrap();
		_update_lock_entries(&mut lock, &resolutions, TARGET);
		assert_eq!(resolutions.len(), 1);
		assert_eq!(lock.tools, vec![
			LockedTool::Github(GithubLock {
				api_url: String::new(),
				full_name: "owner/repo".to_owned(),
				lane: "cli/".to_owned(),
				requested: Version::parse("1"),
				tag_name: "cli/v1.0.0".to_owned(),
				assets: Vec::new(),
			}),
			LockedTool::Github(GithubLock {
				api_url: String::new(),
				full_name: "owner/repo".to_owned(),
				lane: String::new(),
				requested: Version::parse("1.0.0"),
				tag_name: "v1.0.0".to_owned(),
				assets: vec![_asset(TARGET)],
			})
		]);
	}

	#[test]
	fn locks_unrelated_tools() {
		let other = LockedTool::Github(GithubLock {
			api_url: String::new(),
			full_name: "other/repo".to_owned(),
			lane: String::new(),
			requested: Version::parse("1.0.0"),
			tag_name: "v1.0.0".to_owned(),
			assets: Vec::new(),
		});
		let mut lock = Lock {
			version: 1,
			tools: vec![other.clone()],
		};
		let request = ToolRequestSet {
			origins: Vec::new(),
			tool: RequestedTool::Github(GithubRequest {
				api_url: String::new(),
				full_name: "owner/repo".to_owned(),
				lane: String::new(),
				version: Version::parse("1.0.0"),
				search_paths: vec![PathBuf::new()],
				exposed: None,
				rename_shims: None,
			}),
		};
		let entries = vec![(
			request,
			ToolResolution::Github(GithubResolution {
				tag_name: "v1.0.0".to_owned(),
				url: String::new(),
				size: 0,
				format: ArchiveFormat::TarGz,
				sha256: String::new(),
			}),
		)];
		let resolutions = ToolResolutionSet::from_entries(entries, &Lock::default()).unwrap();
		_update_lock_entries(&mut lock, &resolutions, TARGET);
		assert_eq!(resolutions.len(), 1);
		assert_eq!(lock.tools, vec![
			other,
			LockedTool::Github(GithubLock {
				api_url: String::new(),
				full_name: "owner/repo".to_owned(),
				lane: String::new(),
				requested: Version::parse("1.0.0"),
				tag_name: "v1.0.0".to_owned(),
				assets: vec![_asset(TARGET)],
			})
		]);
	}

	#[test]
	fn locks_duplicate_requests() {
		let latest = ToolRequestSet {
			origins: Vec::new(),
			tool: RequestedTool::Github(GithubRequest {
				api_url: String::new(),
				full_name: "owner/repo".to_owned(),
				lane: String::new(),
				version: Version::parse("latest"),
				search_paths: vec![PathBuf::new()],
				exposed: None,
				rename_shims: None,
			}),
		};
		let exact = ToolRequestSet {
			origins: Vec::new(),
			tool: RequestedTool::Github(GithubRequest {
				api_url: String::new(),
				full_name: "owner/repo".to_owned(),
				lane: String::new(),
				version: Version::parse("1.0.0"),
				search_paths: vec![PathBuf::new()],
				exposed: None,
				rename_shims: None,
			}),
		};
		let requests = vec![latest, exact];
		let entries = requests
			.into_iter()
			.map(|request| {
				(
					request,
					ToolResolution::Github(GithubResolution {
						tag_name: "v1.0.0".to_owned(),
						url: String::new(),
						size: 0,
						format: ArchiveFormat::TarGz,
						sha256: String::new(),
					}),
				)
			})
			.collect();
		let resolutions = ToolResolutionSet::from_entries(entries, &Lock::default()).unwrap();
		let mut lock = Lock::default();
		_update_lock_entries(&mut lock, &resolutions, TARGET);
		assert_eq!(resolutions.len(), 1);
		assert_eq!(lock.tools, vec![
			LockedTool::Github(GithubLock {
				api_url: String::new(),
				full_name: "owner/repo".to_owned(),
				lane: String::new(),
				requested: Version::parse("latest"),
				tag_name: "v1.0.0".to_owned(),
				assets: vec![_asset(TARGET)],
			}),
			LockedTool::Github(GithubLock {
				api_url: String::new(),
				full_name: "owner/repo".to_owned(),
				lane: String::new(),
				requested: Version::parse("1.0.0"),
				tag_name: "v1.0.0".to_owned(),
				assets: vec![_asset(TARGET)],
			})
		]);
	}
}
