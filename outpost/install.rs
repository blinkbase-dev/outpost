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
use crate::tools::lock::{self, Identity, LockTarget, LockedTool, Locks};
use crate::tools::resolution_cache::{ResolutionCache, ResolutionCacheError};
use crate::tools::shims;
use crate::tools::tool_request::{self, RequestedTool, ToolRequest, ToolRequestSet};
use crate::ui::{progress, progress_list};

type Error = Box<dyn std::error::Error + Send + Sync>;
type LockEntry = (ToolRequestSet, LockedTool);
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
	// registered configs are only listed so they are never installed or written
	let installable = requests.iter().filter(|request| request.scope != loader::ConfigScope::Registered);
	let writable_locks: Vec<&PathBuf> = configs
		.iter()
		.filter(|config| config.scope != loader::ConfigScope::Registered)
		.map(|config| &config.lock_path)
		.collect();
	// only requests with no lock entry resolve so locked entries stay pinned
	let request_sets = ToolRequestSet::group_by_lock_and_identity(installable);
	let mut locks = Locks::read(&configs)?;
	let unpinned = request_sets
		.iter()
		.filter(|request_set| locks.get(&request_set.lock_paths[0], &request_set.tool.identity()).is_none())
		.cloned()
		.collect::<Vec<_>>();
	// a tool requested by both project and system configs with no entry in either lock resolves once
	let unpinned = ToolRequestSet::group_by_identity(unpinned);
	let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
	let http = Client::builder().user_agent(concat!("outpost/", env!("CARGO_PKG_VERSION"))).build()?;
	let (lock_entries, resolve_err) = if unpinned.is_empty() {
		(Vec::new(), Vec::new())
	} else {
		let (list, sink) = _progress_list(&unpinned);
		let (lock_entries, resolve_err, flush_err) = runtime.block_on(resolve_parallel(unpinned, http.clone(), data_dir, sink))?;
		drop(list);
		// print after the progress clears so a redraw cannot erase the warning
		if let Some(error) = flush_err {
			eprintln!("warning: {error}");
		}
		(lock_entries, resolve_err)
	};
	// write the lock first so a failed resolve or install keeps the resolved entries
	_update_lock_entries(&mut locks, &lock_entries, &requests);
	locks.write(&writable_locks)?;
	if !resolve_err.is_empty() {
		state::register_config(&mut state, &paths.system, &paths.project);
		state::write(data_dir, &state, text.as_deref())?;
		for (request_set, error) in &resolve_err {
			_print_failure(request_set, error);
		}
		return Err(format!("failed to resolve {} tool(s)", resolve_err.len()).into());
	}
	// install tools missing from disk
	let catalog = Catalog::new(target, &locks, &requests);
	let missing = _unsatisfied_by_lock(request_sets, &catalog, tools_dir);
	if missing.is_empty() {
		state::register_config(&mut state, &paths.system, &paths.project);
		return Ok(state::write(data_dir, &state, text.as_deref())?);
	}
	let (resolutions, asset_err) = _resolve_from_lock(missing, target);
	// group by install path so each tool downloads once
	let resolutions = ToolResolutionSet::from_entries(target, resolutions, &locks)?;
	let (bar, sink) = _progress_bar(&resolutions);
	let (installed, install_err) = runtime.block_on(archive::install_parallel(resolutions, http, downloads_dir, tools_dir, sink))?;
	drop(bar);
	drop(runtime);
	// refresh binaries and shims for the newly installed tools
	let installations = catalog.installations_by_path();
	shims::index_installed_binaries(&mut state, tools_dir, installations, &installed)?;
	let index_err = shims::index_shims(&mut state, installations).err();
	state::register_config(&mut state, &paths.system, &paths.project);
	state::write(data_dir, &state, text.as_deref())?;
	let generate_err: Option<Error> = paths
		.shims_dir
		.as_deref()
		.ok_or_else(|| Error::from("no shims directory"))
		.and_then(|dir| shims::generate(&state, dir).map_err(Error::from))
		.err();
	for resolution_set in &installed {
		let install_dir = tools_dir.join(&resolution_set.install_path);
		let version = resolution_set.resolution.tool.version();
		match &resolution_set.request_sets[0].tool {
			RequestedTool::Github(req) => println!("github:{} {version} {}", req.full_name, install_dir.display()),
			RequestedTool::Java(req) => println!("core:java {}-{version} {}", req.distribution, install_dir.display()),
			RequestedTool::Node(_) => println!("core:node {version} {}", install_dir.display()),
			RequestedTool::Python(req) => println!("core:{} {version} {}", python::full_name(req.variant), install_dir.display()),
		}
	}
	let failures = asset_err
		.into_iter()
		.map(|(request_set, error)| (vec![request_set], error))
		.chain(install_err.into_iter().map(|(resolution_set, error)| (resolution_set.request_sets, error)))
		.collect::<Vec<_>>();
	for (request_sets, error) in &failures {
		for request_set in request_sets {
			_print_failure(request_set, error);
		}
	}
	let failed = failures.iter().map(|(request_sets, _)| request_sets.len()).sum::<usize>();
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
	request_sets: Vec<ToolRequestSet>,
	http: Client,
	data_dir: &Path,
	progress: ResolveProgressFn,
) -> Result<(Vec<LockEntry>, Vec<ResolutionFailure>, Option<ResolutionCacheError>), Error> {
	let mut resolutions = Vec::with_capacity(request_sets.len());
	let mut cache = ResolutionCache::load(data_dir, &request_sets);
	let semaphore = Arc::new(Semaphore::new(8));
	let mut handles = Vec::with_capacity(request_sets.len());
	let github_options = Arc::new(GithubOptions::from_process());
	let java_backend = Arc::new(JavaBackend::new(http.clone(), TemurinOptions::from_process()));
	let node_backend = Arc::new(NodeBackend::new(http.clone(), NodeOptions::from_process()));
	let python_backend = Arc::new(PythonBackend::new(http.clone(), PythonOptions::from_process()));
	for (index, request_set) in request_sets.into_iter().enumerate() {
		if let Some(resolution) = cache.get(&request_set.tool) {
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
			resolutions.push((request_set, resolution));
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
				Ok(_permit) => match &request_set.tool {
					RequestedTool::Github(req) => {
						let backend = GithubBackend::new(http, github_options.as_ref().clone().with_api_url(&req.api_url));
						backend.resolve(req).await.map(LockedTool::Github).map_err(Error::from)
					}
					RequestedTool::Java(req) => java_backend.resolve(req).await.map(LockedTool::Java).map_err(Error::from),
					RequestedTool::Node(req) => node_backend.resolve(req).await.map(LockedTool::Node).map_err(Error::from),
					RequestedTool::Python(req) => python_backend.resolve(req).await.map(LockedTool::Python).map_err(Error::from),
				},
				Err(error) => Err(error.into()),
			};
			progress(ResolveProgress {
				index,
				stage: ResolveStage::Resolve,
				done: true,
			});
			(request_set, result)
		}));
	}
	let mut failures = Vec::new();
	for handle in handles {
		let (request_set, result) = handle.await?;
		match result {
			Ok(lock) => {
				cache.put(&request_set.tool, &lock);
				resolutions.push((request_set, lock));
			}
			Err(error) => failures.push((request_set, error)),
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

fn _progress_list(request_sets: &[ToolRequestSet]) -> (Arc<progress_list::ProgressList>, ResolveProgressFn) {
	let labels = request_sets
		.iter()
		.map(|request_set| match &request_set.tool {
			RequestedTool::Github(req) => format!("github:{} {}", req.full_name, req.version.display_with_lane(&req.lane)),
			RequestedTool::Java(req) => format!("core:java {}", req.version.display_with_lane(&format!("{}-", req.distribution))),
			RequestedTool::Node(req) => format!("core:node {}", req.version),
			RequestedTool::Python(req) => format!("core:{} {}", python::full_name(req.variant), req.version),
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
		.map(|resolution_set| match &resolution_set.request_sets[0].tool {
			RequestedTool::Github(request) => format!("github:{} {}", request.full_name, resolution_set.resolution.tool.version()),
			RequestedTool::Java(request) => format!("core:java {}-{}", request.distribution, resolution_set.resolution.tool.version()),
			RequestedTool::Node(_) => format!("core:node {}", resolution_set.resolution.tool.version()),
			RequestedTool::Python(request) => format!("core:{} {}", python::full_name(request.variant), resolution_set.resolution.tool.version()),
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

fn _print_failure(request_set: &ToolRequestSet, error: &Error) {
	match &request_set.tool {
		RequestedTool::Github(req) => eprintln!("github:{} {}: {error}", req.full_name, req.version.display_with_lane(&req.lane)),
		RequestedTool::Java(req) => eprintln!("core:java {}: {error}", req.version.display_with_lane(&format!("{}-", req.distribution))),
		RequestedTool::Node(req) => eprintln!("core:node {}: {error}", req.version),
		RequestedTool::Python(req) => eprintln!("core:{} {}: {error}", python::full_name(req.variant), req.version),
	}
	for config_path in &request_set.config_paths {
		eprintln!("  from {}", config_path.display());
	}
}

fn _update_lock_entries(locks: &mut Locks, lock_entries: &[LockEntry], requests: &[ToolRequest]) {
	// a tool requested by several configs is written to each of their locks
	for (request_set, entry) in lock_entries {
		for path in &request_set.lock_paths {
			locks.upsert(path, entry.clone());
		}
	}
	// prune entries no longer requested by the config that owns the lock
	let requested: HashSet<(&PathBuf, Identity)> = requests.iter().map(|request| (&request.lock_path, request.tool.identity())).collect();
	locks.retain(|path, tool| requested.contains(&(path, tool.identity())));
}

fn _unsatisfied_by_lock(request_sets: Vec<ToolRequestSet>, catalog: &Catalog<'_>, tools_dir: &Path) -> Vec<LockEntry> {
	// entries sharing an install path check the disk once
	let mut checked: HashMap<PathBuf, bool> = HashMap::with_capacity(request_sets.len());
	let mut missing = Vec::new();
	for request_set in request_sets {
		let lock = catalog
			.lock_for(&request_set.lock_paths[0], request_set.tool.identity())
			.expect("every request is locked before installing");
		let install_path = lock.install_path(catalog.target());
		let installed = *checked.entry(install_path).or_insert_with_key(|path| tools_dir.join(path).exists());
		if !installed {
			missing.push((request_set, lock.clone()));
		}
	}
	missing
}

fn _resolve_from_lock(lock_entries: Vec<LockEntry>, target: LockTarget) -> (Vec<ResolutionEntry>, Vec<ResolutionFailure>) {
	let mut resolved = Vec::new();
	let mut failed = Vec::new();
	for (request_set, lock) in lock_entries {
		match lock.asset_for(target) {
			Ok(asset) => resolved.push((request_set, ToolResolution { tool: lock, asset })),
			Err(error) => failed.push((request_set, error.into())),
		}
	}
	(resolved, failed)
}

#[cfg(test)]
mod unsatisfied_tests {
	use std::collections::BTreeMap;
	use std::path::PathBuf;

	use tempfile::TempDir;

	use super::*;
	use crate::backend::_backend::ArchiveFormat;
	use crate::config::loader::ConfigScope;
	use crate::tools::lock::{GithubAsset, GithubLock, Lock};
	use crate::tools::tool_request::GithubRequest;
	use crate::tools::version::Version;

	fn _tools_dir(install_paths: &[&str]) -> TempDir {
		let dir = tempfile::tempdir().unwrap();
		for install_path in install_paths {
			std::fs::create_dir_all(dir.path().join(install_path)).unwrap();
		}
		dir
	}

	fn _locks(tools: Vec<LockedTool>) -> Locks {
		Locks::new(BTreeMap::from([(PathBuf::from("outpost.lock"), Lock { version: 1, tools })]))
	}

	fn _locked(requested: &str, tag_name: &str, assets: Vec<GithubAsset>) -> LockedTool {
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
			config_path: PathBuf::new(),
			scope: ConfigScope::Project,
			lock_path: PathBuf::from("outpost.lock"),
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

	#[test]
	fn treats_shared_install_path_as_installed() {
		let tools = _tools_dir(&["github_owner_repo/1.0.0"]);
		let locks = _locks(vec![_locked("latest", "v1.0.0", Vec::new()), _locked("1.0.0", "v1.0.0", Vec::new())]);
		let request_sets = ToolRequestSet::group_by_lock_and_identity(&[_request("owner/repo", "", "latest"), _request("owner/repo", "", "1.0.0")]);
		let missing = _unsatisfied_by_lock(request_sets, &Catalog::new(LockTarget::X86_64LinuxGnu, &locks, &[]), tools.path());
		assert!(missing.is_empty());
	}

	#[test]
	fn treats_tool_with_existing_directory_as_installed() {
		let tools = _tools_dir(&["github_owner_repo/1.2.3"]);
		let locks = _locks(vec![_locked("1.2.3", "v1.2.3", Vec::new())]);
		let request_sets = ToolRequestSet::group_by_lock_and_identity(&[_request("owner/repo", "", "1.2.3")]);
		let missing = _unsatisfied_by_lock(request_sets, &Catalog::new(LockTarget::X86_64LinuxGnu, &locks, &[]), tools.path());
		assert!(missing.is_empty());
	}

	#[test]
	fn treats_tool_with_missing_directory_as_not_installed() {
		let tools = _tools_dir(&[]);
		let locks = _locks(vec![_locked("1.2.3", "v1.2.3", Vec::new())]);
		let request_sets = ToolRequestSet::group_by_lock_and_identity(&[_request("owner/repo", "", "1.2.3")]);
		let missing = _unsatisfied_by_lock(request_sets, &Catalog::new(LockTarget::X86_64LinuxGnu, &locks, &[]), tools.path());
		assert_eq!(missing.len(), 1);
	}

	#[test]
	fn treats_mixed_batch_as_partially_missing() {
		let tools = _tools_dir(&["github_owner_repo/1.2.3"]);
		let locks = _locks(vec![_locked("1.2.3", "v1.2.3", Vec::new()), _locked("2.0.0", "v2.0.0", Vec::new())]);
		let request_sets = ToolRequestSet::group_by_lock_and_identity(&[_request("owner/repo", "", "1.2.3"), _request("owner/repo", "", "2.0.0")]);
		let missing = _unsatisfied_by_lock(request_sets, &Catalog::new(LockTarget::X86_64LinuxGnu, &locks, &[]), tools.path());
		assert_eq!(missing.len(), 1);
		assert_eq!(missing[0].1.version(), "v2.0.0");
	}

	#[test]
	fn resolves_locked_asset_for_target() {
		let sha256 = "0".repeat(64);
		let asset = GithubAsset {
			targets: vec![LockTarget::Aarch64Macos],
			url: String::new(),
			size: 0,
			format: ArchiveFormat::TarGz,
			integrity: format!("sha256:{sha256}"),
		};
		let locks = _locks(vec![_locked("latest", "v1.0.0", vec![asset])]);
		let tools = _tools_dir(&[]);
		let request_sets = ToolRequestSet::group_by_lock_and_identity(&[_request("owner/repo", "", "latest")]);
		let missing = _unsatisfied_by_lock(request_sets, &Catalog::new(LockTarget::Aarch64Macos, &locks, &[]), tools.path());
		let (resolved, failed) = _resolve_from_lock(missing.clone(), LockTarget::Aarch64Macos);
		let (_, resolution) = &resolved[0];
		assert_eq!(resolution.tool.version(), "v1.0.0");
		assert_eq!(resolution.asset.digest(), Some(("sha256", sha256.as_str())));
		assert!(failed.is_empty());
		// a target with no locked asset fails instead of resolving again
		let (resolved, failed) = _resolve_from_lock(missing, LockTarget::X86_64LinuxGnu);
		assert!(resolved.is_empty());
		assert_eq!(failed[0].1.to_string(), "no asset locked for x86_64-linux-gnu in v1.0.0");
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
	use crate::tools::lock::{GithubAsset, GithubLock};
	use crate::tools::tool_request::GithubRequest;
	use crate::tools::version::Version;

	fn http() -> Client {
		Client::builder().user_agent(concat!("outpost/", env!("CARGO_PKG_VERSION"))).build().unwrap()
	}

	fn _request_set(api_url: &str, full_name: &str) -> ToolRequestSet {
		ToolRequestSet {
			config_paths: Vec::new(),
			lock_paths: vec![PathBuf::from("outpost.lock")],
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

	fn _locked(request_set: &ToolRequestSet, checksum: &str) -> LockedTool {
		let RequestedTool::Github(req) = &request_set.tool else {
			unreachable!("the requests are github requests");
		};
		LockedTool::Github(GithubLock {
			api_url: req.api_url.clone(),
			full_name: req.full_name.clone(),
			lane: req.lane.clone(),
			requested: req.version.clone(),
			tag_name: "v1.0.0".to_owned(),
			assets: vec![GithubAsset {
				targets: vec![LockTarget::X86_64LinuxGnu],
				url: String::new(),
				size: 0,
				format: ArchiveFormat::TarGz,
				integrity: format!("sha256:{checksum}"),
			}],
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
		let request_sets = vec![
			_request_set(&api_url, "owner/cached"),
			_request_set(&api_url, "owner/fresh"),
			_request_set(&api_url, "owner/missing"),
		];
		let data_dir = tempfile::tempdir().unwrap();
		// seed the cache so owner/cached never reaches the server
		let mut cache = ResolutionCache::load(data_dir.path(), &request_sets[..1]);
		cache.put(&request_sets[0].tool, &_locked(&request_sets[0], &cached_checksum));
		cache.flush().unwrap();
		let (progress, events) = _progress_events();
		let (resolutions, failures, flush_err) = resolve_parallel(request_sets, http(), data_dir.path(), progress).await.unwrap();
		assert_eq!(resolutions.len(), 2);
		assert_eq!(failures.len(), 1);
		assert!(flush_err.is_none());
		let checksum = |full_name: &str| {
			let entry = resolutions
				.iter()
				.find(|(request_set, _)| matches!(&request_set.tool, RequestedTool::Github(req) if req.full_name == full_name));
			let Some((_, LockedTool::Github(lock))) = entry else {
				return None;
			};
			lock.assets[0].integrity.strip_prefix("sha256:").map(str::to_owned)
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
	use std::collections::BTreeMap;
	use std::path::PathBuf;

	use super::*;
	use crate::backend::_backend::ArchiveFormat;
	use crate::config::loader::ConfigScope;
	use crate::tools::lock::{GithubAsset, GithubLock, Lock};
	use crate::tools::tool_request::GithubRequest;
	use crate::tools::version::Version;

	const TARGET: LockTarget = LockTarget::X86_64LinuxGnu;

	fn _request(full_name: &str, lane: &str, version: &str) -> ToolRequest {
		ToolRequest {
			config_path: PathBuf::from("outpost.toml"),
			scope: ConfigScope::Project,
			lock_path: PathBuf::from("outpost.lock"),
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

	// every request resolves to the same tag
	fn _resolved(requests: &[ToolRequest], tag_name: &str) -> Vec<LockEntry> {
		let mut entries = Vec::new();
		for request_set in ToolRequestSet::group_by_lock_and_identity(requests) {
			let RequestedTool::Github(req) = &request_set.tool else {
				unreachable!("the requests are github requests");
			};
			let entry = LockedTool::Github(GithubLock {
				api_url: String::new(),
				full_name: req.full_name.clone(),
				lane: req.lane.clone(),
				requested: req.version.clone(),
				tag_name: tag_name.to_owned(),
				assets: vec![_asset(TARGET)],
			});
			entries.push((request_set, entry));
		}
		entries
	}

	fn _locks(tools: Vec<LockedTool>) -> Locks {
		Locks::new(BTreeMap::from([(PathBuf::from("outpost.lock"), Lock { version: 1, tools })]))
	}

	fn _locked(full_name: &str, lane: &str, requested: &str, tag_name: &str, assets: Vec<GithubAsset>) -> LockedTool {
		LockedTool::Github(GithubLock {
			api_url: String::new(),
			full_name: full_name.to_owned(),
			lane: lane.to_owned(),
			requested: Version::parse(requested),
			tag_name: tag_name.to_owned(),
			assets,
		})
	}

	// the resolved entries carry no checksum, so the integrity is empty
	fn _asset(target: LockTarget) -> GithubAsset {
		GithubAsset {
			targets: vec![target],
			url: String::new(),
			size: 0,
			format: ArchiveFormat::TarGz,
			integrity: String::new(),
		}
	}

	#[test]
	fn locks_resolved_tools() {
		let mut locks = _locks(Vec::new());
		let requests = [_request("owner/repo", "", "1.0.0")];
		_update_lock_entries(&mut locks, &_resolved(&requests, "v1.2.3"), &requests);
		let expected = [_locked("owner/repo", "", "1.0.0", "v1.2.3", vec![_asset(TARGET)])];
		assert_eq!(locks.iter().next().unwrap().1.tools, expected);
	}

	#[test]
	fn locks_newer_tag_replacing_older() {
		let mut locks = _locks(Vec::new());
		let requests = [_request("owner/repo", "", "latest")];
		// add the older entry first so replacing it checks its index
		_update_lock_entries(&mut locks, &_resolved(&requests, "v1.0.0"), &requests);
		_update_lock_entries(&mut locks, &_resolved(&requests, "v2.0.0"), &requests);
		let expected = [_locked("owner/repo", "", "latest", "v2.0.0", vec![_asset(TARGET)])];
		assert_eq!(locks.iter().next().unwrap().1.tools, expected);
	}

	#[test]
	fn locks_requests_separately() {
		let cli = _locked("owner/repo", "cli/", "1", "cli/v1.0.0", Vec::new());
		let mut locks = _locks(vec![cli.clone()]);
		// the cli request is already locked so only the other one is resolved
		let requests = [_request("owner/repo", "cli/", "1"), _request("owner/repo", "", "1.0.0")];
		_update_lock_entries(&mut locks, &_resolved(&requests[1..], "v1.0.0"), &requests);
		let expected = [cli, _locked("owner/repo", "", "1.0.0", "v1.0.0", vec![_asset(TARGET)])];
		assert_eq!(locks.iter().next().unwrap().1.tools, expected);
	}

	#[test]
	fn locks_unrelated_tools() {
		let other = _locked("other/repo", "", "1.0.0", "v1.0.0", Vec::new());
		let mut locks = _locks(vec![other.clone()]);
		// the other request is already locked so only owner/repo is resolved
		let requests = [_request("other/repo", "", "1.0.0"), _request("owner/repo", "", "1.0.0")];
		_update_lock_entries(&mut locks, &_resolved(&requests[1..], "v1.0.0"), &requests);
		let expected = [other, _locked("owner/repo", "", "1.0.0", "v1.0.0", vec![_asset(TARGET)])];
		assert_eq!(locks.iter().next().unwrap().1.tools, expected);
	}

	#[test]
	fn locks_duplicate_requests() {
		let mut locks = _locks(Vec::new());
		let requests = [_request("owner/repo", "", "latest"), _request("owner/repo", "", "1.0.0")];
		_update_lock_entries(&mut locks, &_resolved(&requests, "v1.0.0"), &requests);
		let expected = [
			_locked("owner/repo", "", "latest", "v1.0.0", vec![_asset(TARGET)]),
			_locked("owner/repo", "", "1.0.0", "v1.0.0", vec![_asset(TARGET)]),
		];
		assert_eq!(locks.iter().next().unwrap().1.tools, expected);
	}

	#[test]
	fn prunes_unrequested_rows_per_lock() {
		let system = PathBuf::from("system/outpost.lock");
		let project = PathBuf::from("project/outpost.lock");
		let entry = _locked("owner/repo", "", "1.0.0", "v1.0.0", Vec::new());
		let mut locks = Locks::new(BTreeMap::from([(system.clone(), Lock::default()), (project.clone(), Lock::default())]));
		for path in [&system, &project] {
			locks.upsert(path, entry.clone());
		}
		// only the project config still requests the tool
		let mut request = _request("owner/repo", "", "1.0.0");
		request.lock_path = project.clone();
		_update_lock_entries(&mut locks, &[], &[request]);
		assert_eq!(locks.get(&system, &entry.identity()), None);
		assert_eq!(locks.get(&project, &entry.identity()), Some(&entry));
	}
}
