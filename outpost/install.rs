use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use reqwest::Client;
use tokio::sync::Semaphore;

use crate::backend::github::{GithubBackend, GithubOptions};
use crate::backend::java::{JavaBackend, TemurinOptions};
use crate::backend::node::{NodeBackend, NodeOptions};
use crate::backend::python::{PythonBackend, PythonOptions};
use crate::config::{loader, locate, state};
use crate::tools::archive::{self, ToolResolution};
use crate::tools::catalog::Catalog;
use crate::tools::lock::{self, LockTarget, LockedTool, Locks};
use crate::tools::resolution_cache::ResolutionCache;
use crate::tools::shims;
use crate::tools::tool_request::{self, ToolRequest};
use crate::tools::tool_spec::Identity;
use crate::ui::{progress, progress_list};

type Error = Box<dyn std::error::Error + Send + Sync>;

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
	let mut locks = Locks::read(&configs)?;
	let unpinned = _unpinned_requests(&locks, installable);
	let identities: Vec<Identity> = unpinned.iter().map(|(identity, _)| identity.clone()).collect();
	let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
	let http = Client::builder().user_agent(concat!("outpost/", env!("CARGO_PKG_VERSION"))).build()?;
	let resolved = if identities.is_empty() {
		Vec::new()
	} else {
		let mut cache = ResolutionCache::load(data_dir, &identities);
		let (list, sink) = _progress_list(&identities);
		let resolved = runtime.block_on(resolve_parallel(identities, &mut cache, http.clone(), sink))?;
		drop(list);
		// print after the progress clears so a redraw cannot erase the warning
		if let Err(error) = cache.flush() {
			eprintln!("warning: {error}");
		}
		resolved
	};
	// write the lock first so a failed resolve or install keeps the resolved entries
	let resolve_err = _update_lock_entries(&mut locks, unpinned, resolved, &requests);
	locks.check()?;
	locks.write(&writable_locks)?;
	if !resolve_err.is_empty() {
		state::register_config(&mut state, &paths.system, &paths.project);
		state::write(data_dir, &state, text.as_deref())?;
		for (identity, tool_requests, error) in &resolve_err {
			eprintln!("{identity}: {error}");
			for request in tool_requests {
				eprintln!("  from {}", request.config_path.display());
			}
		}
		return Err(format!("failed to resolve {} tool(s)", resolve_err.len()).into());
	}
	// install tools missing from disk
	let catalog = Catalog::new(target, &locks, &requests);
	let missing = _missing_installs(&locks, &writable_locks, target, tools_dir);
	if missing.is_empty() {
		state::register_config(&mut state, &paths.system, &paths.project);
		return Ok(state::write(data_dir, &state, text.as_deref())?);
	}
	let (resolutions, asset_err) = _resolve_from_lock(missing, target);
	let (bar, sink) = _progress_bar(&resolutions);
	let (installed, install_err) = runtime.block_on(archive::install_parallel(resolutions, target, http, downloads_dir, tools_dir, sink))?;
	drop(bar);
	drop(runtime);
	// refresh binaries and shims for the newly installed tools
	let installations = catalog.installations_by_path();
	let installed_paths: Vec<PathBuf> = installed.iter().map(|resolution| resolution.tool.install_path(target)).collect();
	shims::index_installed_binaries(&mut state, tools_dir, installations, &installed_paths)?;
	let index_err = shims::index_shims(&mut state, installations).err();
	state::register_config(&mut state, &paths.system, &paths.project);
	state::write(data_dir, &state, text.as_deref())?;
	let generate_err: Option<Error> = paths
		.shims_dir
		.as_deref()
		.ok_or_else(|| Error::from("no shims directory"))
		.and_then(|dir| shims::generate(&state, dir).map_err(Error::from))
		.err();
	for resolution in &installed {
		let install_dir = tools_dir.join(resolution.tool.install_path(target));
		println!("{} {}", resolution.tool, install_dir.display());
	}
	for (tool, error) in &asset_err {
		eprintln!("{tool}: {error}");
	}
	for (resolution, error) in &install_err {
		eprintln!("{}: {error}", resolution.tool);
	}
	let failed = asset_err.len() + install_err.len();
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

fn _unpinned_requests<'a>(locks: &Locks, requests: impl IntoIterator<Item = &'a ToolRequest>) -> Vec<(Identity, Vec<&'a ToolRequest>)> {
	let mut index: HashMap<Identity, usize> = HashMap::new();
	let mut unpinned: Vec<(Identity, Vec<&'a ToolRequest>)> = Vec::new();
	for request in requests {
		let identity = request.tool.identity();
		// skip requests with an entry in their own lock so locked entries stay pinned
		if locks.tool(&request.lock_path, &identity).is_some() {
			continue;
		}
		// group by identity so a tool requested by several configs resolves once
		match index.get(&identity) {
			Some(&index) => unpinned[index].1.push(request),
			None => {
				index.insert(identity.clone(), unpinned.len());
				unpinned.push((identity, vec![request]));
			}
		}
	}
	unpinned
}

async fn resolve_parallel(
	identities: Vec<Identity>,
	cache: &mut ResolutionCache,
	http: Client,
	progress: ResolveProgressFn,
) -> Result<Vec<Result<LockedTool, Error>>, Error> {
	let mut resolved: Vec<Option<Result<LockedTool, Error>>> = identities.iter().map(|_| None).collect();
	let semaphore = Arc::new(Semaphore::new(8));
	let mut handles = Vec::with_capacity(identities.len());
	let github_options = Arc::new(GithubOptions::from_process());
	let java_backend = Arc::new(JavaBackend::new(http.clone(), TemurinOptions::from_process()));
	let node_backend = Arc::new(NodeBackend::new(http.clone(), NodeOptions::from_process()));
	let python_backend = Arc::new(PythonBackend::new(http.clone(), PythonOptions::from_process()));
	for (index, identity) in identities.into_iter().enumerate() {
		if let Some(resolution) = cache.get(&identity) {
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
			resolved[index] = Some(Ok(resolution));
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
				Ok(_permit) => match &identity {
					Identity::Github(identity) => {
						let backend = GithubBackend::new(http, github_options.as_ref().clone().with_api_url(&identity.api_url));
						backend.resolve(identity).await.map(LockedTool::Github).map_err(Error::from)
					}
					Identity::Java(identity) => java_backend.resolve(identity).await.map(LockedTool::Java).map_err(Error::from),
					Identity::Node(identity) => node_backend.resolve(identity).await.map(LockedTool::Node).map_err(Error::from),
					Identity::Python(identity) => python_backend.resolve(identity).await.map(LockedTool::Python).map_err(Error::from),
				},
				Err(error) => Err(error.into()),
			};
			progress(ResolveProgress {
				index,
				stage: ResolveStage::Resolve,
				done: true,
			});
			(index, result)
		}));
	}
	for handle in handles {
		let (index, result) = handle.await?;
		if let Ok(lock) = &result {
			cache.put(lock);
		}
		resolved[index] = Some(result);
	}
	Ok(
		resolved
			.into_iter()
			.map(|result| result.expect("every identity is cached or spawned"))
			.collect(),
	)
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

fn _progress_list(identities: &[Identity]) -> (Arc<progress_list::ProgressList>, ResolveProgressFn) {
	let labels = identities.iter().map(Identity::to_string).collect::<Vec<_>>();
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

fn _progress_bar(resolutions: &[ToolResolution]) -> (Arc<progress::ProgressBar>, archive::ProgressFn) {
	let labels = resolutions.iter().map(|resolution| resolution.tool.to_string()).collect::<Vec<_>>();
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

fn _update_lock_entries<'a>(
	locks: &mut Locks,
	unpinned: Vec<(Identity, Vec<&'a ToolRequest>)>,
	resolved: Vec<Result<LockedTool, Error>>,
	requests: &[ToolRequest],
) -> Vec<(Identity, Vec<&'a ToolRequest>, Error)> {
	let mut failures = Vec::new();
	for ((identity, tool_requests), result) in unpinned.into_iter().zip(resolved) {
		match result {
			// a tool requested by several configs is written to each of their locks
			Ok(entry) => {
				for request in &tool_requests {
					locks.upsert(&request.lock_path, entry.clone());
				}
			}
			Err(error) => failures.push((identity, tool_requests, error)),
		}
	}
	// prune entries no longer requested by the config that owns the lock
	let requested: HashSet<(&PathBuf, Identity)> = requests.iter().map(|request| (&request.lock_path, request.tool.identity())).collect();
	locks.retain(|path, tool| requested.contains(&(path, tool.identity())));
	failures
}

fn _missing_installs<'a>(locks: &'a Locks, writable_locks: &[&PathBuf], target: LockTarget, tools_dir: &Path) -> Vec<&'a LockedTool> {
	let mut seen = HashSet::new();
	let mut missing = Vec::new();
	for lock_path in writable_locks {
		let Some(lock) = locks.lock(lock_path) else {
			continue;
		};
		for tool in &lock.tools {
			let install_path = tool.install_path(target);
			if seen.insert(install_path.clone()) && !tools_dir.join(&install_path).exists() {
				missing.push(tool);
			}
		}
	}
	missing
}

fn _resolve_from_lock(tools: Vec<&LockedTool>, target: LockTarget) -> (Vec<ToolResolution>, Vec<(&LockedTool, Error)>) {
	let mut resolved = Vec::new();
	let mut failed = Vec::new();
	for tool in tools {
		match tool.asset_for(target) {
			Ok(asset) => resolved.push(ToolResolution { tool: tool.clone(), asset }),
			Err(error) => failed.push((tool, error.into())),
		}
	}
	(resolved, failed)
}

#[cfg(test)]
mod missing_installs_tests {
	use std::collections::BTreeMap;
	use std::path::PathBuf;

	use tempfile::TempDir;

	use super::*;
	use crate::backend::_backend::ArchiveFormat;
	use crate::tools::lock::{GithubAsset, GithubLock, Lock};
	use crate::tools::tool_spec::GithubIdentity;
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
			identity: GithubIdentity {
				api_url: String::new(),
				full_name: "owner/repo".to_owned(),
				lane: String::new(),
				requested: Version::parse(requested),
			},
			tag_name: tag_name.to_owned(),
			assets,
		})
	}

	#[test]
	fn treats_shared_install_path_as_installed() {
		let tools = _tools_dir(&["github_owner_repo/1.0.0"]);
		let locks = _locks(vec![_locked("latest", "v1.0.0", Vec::new()), _locked("1.0.0", "v1.0.0", Vec::new())]);
		let missing = _missing_installs(&locks, &[&PathBuf::from("outpost.lock")], LockTarget::X86_64LinuxGnu, tools.path());
		assert!(missing.is_empty());
	}

	#[test]
	fn treats_tool_with_existing_directory_as_installed() {
		let tools = _tools_dir(&["github_owner_repo/1.2.3"]);
		let locks = _locks(vec![_locked("1.2.3", "v1.2.3", Vec::new())]);
		let missing = _missing_installs(&locks, &[&PathBuf::from("outpost.lock")], LockTarget::X86_64LinuxGnu, tools.path());
		assert!(missing.is_empty());
	}

	#[test]
	fn treats_tool_with_missing_directory_as_not_installed() {
		let tools = _tools_dir(&[]);
		let locks = _locks(vec![_locked("1.2.3", "v1.2.3", Vec::new())]);
		let missing = _missing_installs(&locks, &[&PathBuf::from("outpost.lock")], LockTarget::X86_64LinuxGnu, tools.path());
		assert_eq!(missing.len(), 1);
	}

	#[test]
	fn treats_mixed_batch_as_partially_missing() {
		let tools = _tools_dir(&["github_owner_repo/1.2.3"]);
		let locks = _locks(vec![_locked("1.2.3", "v1.2.3", Vec::new()), _locked("2.0.0", "v2.0.0", Vec::new())]);
		let missing = _missing_installs(&locks, &[&PathBuf::from("outpost.lock")], LockTarget::X86_64LinuxGnu, tools.path());
		assert_eq!(missing.len(), 1);
		assert_eq!(missing[0].version(), "v2.0.0");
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
		let missing = _missing_installs(&locks, &[&PathBuf::from("outpost.lock")], LockTarget::Aarch64Macos, tools.path());
		let (resolved, failed) = _resolve_from_lock(missing.clone(), LockTarget::Aarch64Macos);
		assert_eq!(resolved[0].tool.version(), "v1.0.0");
		assert_eq!(resolved[0].asset.digest(), Some(("sha256", sha256.as_str())));
		assert!(failed.is_empty());
		// a target with no locked asset fails instead of resolving again
		let (resolved, failed) = _resolve_from_lock(missing, LockTarget::X86_64LinuxGnu);
		assert!(resolved.is_empty());
		assert_eq!(failed[0].1.to_string(), "no asset locked for x86_64-linux-gnu in v1.0.0");
	}
}

#[cfg(test)]
mod resolve_tests {
	use std::sync::Mutex;

	use serde_json::json;
	use wiremock::matchers::{method, path};
	use wiremock::{Mock, MockServer, ResponseTemplate};

	use super::*;
	use crate::backend::_backend::ArchiveFormat;
	use crate::tools::lock::{GithubAsset, GithubLock};
	use crate::tools::tool_spec::GithubIdentity;
	use crate::tools::version::Version;

	fn http() -> Client {
		Client::builder().user_agent(concat!("outpost/", env!("CARGO_PKG_VERSION"))).build().unwrap()
	}

	fn _identity(api_url: &str, full_name: &str) -> Identity {
		Identity::Github(GithubIdentity {
			api_url: api_url.to_owned(),
			full_name: full_name.to_owned(),
			lane: String::new(),
			requested: Version::parse("latest"),
		})
	}

	fn _locked(identity: &Identity, checksum: &str) -> LockedTool {
		let Identity::Github(identity) = identity else {
			unreachable!("the identities are github identities");
		};
		LockedTool::Github(GithubLock {
			identity: identity.clone(),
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
		let identities = vec![
			_identity(&api_url, "owner/cached"),
			_identity(&api_url, "owner/fresh"),
			_identity(&api_url, "owner/missing"),
		];
		let data_dir = tempfile::tempdir().unwrap();
		// seed the cache so owner/cached never reaches the server
		let mut cache = ResolutionCache::load(data_dir.path(), &identities[..1]);
		cache.put(&_locked(&identities[0], &cached_checksum));
		cache.flush().unwrap();
		let mut cache = ResolutionCache::load(data_dir.path(), &identities);
		let (progress, events) = _progress_events();
		let resolved = resolve_parallel(identities, &mut cache, http(), progress).await.unwrap();
		cache.flush().unwrap();
		let checksum = |index: usize| {
			let Ok(LockedTool::Github(lock)) = &resolved[index] else {
				return None;
			};
			lock.assets[0].integrity.strip_prefix("sha256:").map(str::to_owned)
		};
		// the cached checksum survives a flush and the fresh one drops the digest prefix
		assert_eq!(checksum(0), Some(cached_checksum));
		assert_eq!(checksum(1), Some(fresh_checksum));
		assert!(resolved[2].is_err());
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
	use crate::tools::tool_request::{GithubRequest, RequestedTool};
	use crate::tools::tool_spec::GithubIdentity;
	use crate::tools::version::Version;

	const TARGET: LockTarget = LockTarget::X86_64LinuxGnu;

	fn _request(full_name: &str, lane: &str, version: &str) -> ToolRequest {
		ToolRequest {
			config_path: PathBuf::from("outpost.toml"),
			scope: ConfigScope::Project,
			lock_path: PathBuf::from("outpost.lock"),
			tool: RequestedTool::Github(GithubRequest {
				identity: GithubIdentity {
					api_url: String::new(),
					full_name: full_name.to_owned(),
					lane: lane.to_owned(),
					requested: Version::parse(version),
				},
				search_paths: vec![PathBuf::new()],
				exposed: None,
				rename_shims: None,
			}),
		}
	}

	fn _unpinned(requests: &[ToolRequest]) -> Vec<(Identity, Vec<&ToolRequest>)> {
		requests.iter().map(|request| (request.tool.identity(), vec![request])).collect()
	}

	fn _resolved(requests: &[ToolRequest], tag_name: &str) -> Vec<Result<LockedTool, Error>> {
		let mut resolved = Vec::new();
		for request in requests {
			let RequestedTool::Github(req) = &request.tool else {
				unreachable!("the requests are github requests");
			};
			resolved.push(Ok(LockedTool::Github(GithubLock {
				identity: req.identity.clone(),
				tag_name: tag_name.to_owned(),
				assets: vec![_asset(TARGET)],
			})));
		}
		resolved
	}

	fn _locks(tools: Vec<LockedTool>) -> Locks {
		Locks::new(BTreeMap::from([(PathBuf::from("outpost.lock"), Lock { version: 1, tools })]))
	}

	fn _locked(full_name: &str, lane: &str, requested: &str, tag_name: &str, assets: Vec<GithubAsset>) -> LockedTool {
		LockedTool::Github(GithubLock {
			identity: GithubIdentity {
				api_url: String::new(),
				full_name: full_name.to_owned(),
				lane: lane.to_owned(),
				requested: Version::parse(requested),
			},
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
		_update_lock_entries(&mut locks, _unpinned(&requests), _resolved(&requests, "v1.2.3"), &requests);
		let expected = [_locked("owner/repo", "", "1.0.0", "v1.2.3", vec![_asset(TARGET)])];
		assert_eq!(locks.iter().next().unwrap().1.tools, expected);
	}

	#[test]
	fn locks_newer_tag_replacing_older() {
		let mut locks = _locks(Vec::new());
		let requests = [_request("owner/repo", "", "latest")];
		// add the older entry first so replacing it checks its index
		_update_lock_entries(&mut locks, _unpinned(&requests), _resolved(&requests, "v1.0.0"), &requests);
		_update_lock_entries(&mut locks, _unpinned(&requests), _resolved(&requests, "v2.0.0"), &requests);
		let expected = [_locked("owner/repo", "", "latest", "v2.0.0", vec![_asset(TARGET)])];
		assert_eq!(locks.iter().next().unwrap().1.tools, expected);
	}

	#[test]
	fn locks_requests_separately() {
		let cli = _locked("owner/repo", "cli/", "1", "cli/v1.0.0", Vec::new());
		let mut locks = _locks(vec![cli.clone()]);
		// the cli request is already locked so only the other one is resolved
		let requests = [_request("owner/repo", "cli/", "1"), _request("owner/repo", "", "1.0.0")];
		_update_lock_entries(&mut locks, _unpinned(&requests[1..]), _resolved(&requests[1..], "v1.0.0"), &requests);
		let expected = [cli, _locked("owner/repo", "", "1.0.0", "v1.0.0", vec![_asset(TARGET)])];
		assert_eq!(locks.iter().next().unwrap().1.tools, expected);
	}

	#[test]
	fn locks_unrelated_tools() {
		let other = _locked("other/repo", "", "1.0.0", "v1.0.0", Vec::new());
		let mut locks = _locks(vec![other.clone()]);
		// the other request is already locked so only owner/repo is resolved
		let requests = [_request("other/repo", "", "1.0.0"), _request("owner/repo", "", "1.0.0")];
		_update_lock_entries(&mut locks, _unpinned(&requests[1..]), _resolved(&requests[1..], "v1.0.0"), &requests);
		let expected = [other, _locked("owner/repo", "", "1.0.0", "v1.0.0", vec![_asset(TARGET)])];
		assert_eq!(locks.iter().next().unwrap().1.tools, expected);
	}

	#[test]
	fn locks_duplicate_requests() {
		let mut locks = _locks(Vec::new());
		let requests = [_request("owner/repo", "", "latest"), _request("owner/repo", "", "1.0.0")];
		_update_lock_entries(&mut locks, _unpinned(&requests), _resolved(&requests, "v1.0.0"), &requests);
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
		_update_lock_entries(&mut locks, Vec::new(), Vec::new(), &[request]);
		assert_eq!(locks.tool(&system, &entry.identity()), None);
		assert_eq!(locks.tool(&project, &entry.identity()), Some(&entry));
	}
}
