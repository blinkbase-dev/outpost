use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::future::join_all;
use rayon::{ThreadPool, ThreadPoolBuilder};
use reqwest::Client;
use tokio::sync::Semaphore;

use crate::backend::github::{GithubBackend, GithubOptions};
use crate::backend::java::{JavaBackend, TemurinOptions};
use crate::backend::node::{NodeBackend, NodeOptions};
use crate::backend::python::{PythonBackend, PythonOptions};
use crate::backend::rust::{self, RustBackend, RustOptions};
use crate::config::{loader, locate, state};
use crate::tools::catalog::Catalog;
use crate::tools::lock::{self, Installer, LockTarget, LockedTool, Locks};
use crate::tools::resolution_cache::ResolutionCache;
use crate::tools::tool_request::{self, ToolRequest};
use crate::tools::tool_spec::Identity;
use crate::tools::{archive, shims};
use crate::ui::{progress, progress_list};

type Error = Box<dyn std::error::Error + Send + Sync>;

pub(crate) fn install() -> Result<(), Error> {
	let cwd = std::env::current_dir()?;
	let paths = locate::locate(&cwd)?;
	let data_dir = paths.data_dir.as_deref().ok_or("no data directory")?;
	let downloads_dir = paths.downloads_dir.as_deref().ok_or("no downloads directory")?;
	let tools_dir = paths.tools_dir.as_deref().ok_or("no tools directory")?;
	let shims_dir = paths.shims_dir.as_deref().ok_or("no shims directory")?;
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
	_update_lock_entries(&mut locks, &unpinned, &resolved, &requests);
	locks.check()?;
	locks.write(&writable_locks)?;
	let resolve_failed = resolved.iter().filter(|result| result.is_err()).count();
	if resolve_failed > 0 {
		state::register_config(&mut state, &paths.system, &paths.project);
		state::write(data_dir, &state, text.as_deref())?;
		let mut messages = Vec::new();
		for ((identity, tool_requests), result) in unpinned.iter().zip(&resolved) {
			if let Err(error) = result {
				messages.push(format!("{identity}: {error}"));
				messages.extend(tool_requests.iter().map(|request| format!("  from {}", request.config_path.display())));
			}
		}
		messages.push(format!("failed to resolve {resolve_failed} tool(s)"));
		return Err(messages.join("\n").into());
	}
	// install tools missing from disk
	let catalog = Catalog::new(target, &locks, &requests);
	let missing = _missing_installs(&catalog, &writable_locks, tools_dir);
	let semaphore = Arc::new(Semaphore::new(8));
	let pool = Arc::new(ThreadPoolBuilder::new().build()?);
	let (bar, offsets) = _progress_bar(&missing);
	let installers = missing.iter().map(|(installer, tools)| {
		_install(
			*installer,
			tools,
			&catalog,
			&http,
			&semaphore,
			&pool,
			downloads_dir,
			tools_dir,
			&bar,
			offsets[installer],
		)
	});
	let installs = runtime.block_on(join_all(installers));
	drop(bar);
	drop(runtime);
	let mut installed_paths = Vec::new();
	let mut install_err = Vec::new();
	for (&(_, tool), result) in missing.values().flatten().zip(installs.into_iter().flatten()) {
		match result {
			Ok(()) => {
				let install_path = tool.install_path(target);
				println!("{tool} {}", tools_dir.join(&install_path).display());
				installed_paths.push(install_path);
			}
			Err(error) => install_err.push((tool, error)),
		}
	}
	// index binaries of new installs and rebuild every shim so config changes apply
	let pinned_installs = catalog.pinned_installs();
	shims::index_binaries_at(&mut state, tools_dir, pinned_installs, Some(installed_paths.as_slice()))?;
	let index_err = shims::index_shims(&mut state, pinned_installs).err();
	state::register_config(&mut state, &paths.system, &paths.project);
	state::write(data_dir, &state, text.as_deref())?;
	let generate_err = shims::generate(&state, shims_dir).err();
	let mut messages: Vec<String> = install_err.iter().map(|(tool, error)| format!("{tool}: {error}")).collect();
	if !install_err.is_empty() {
		messages.push(format!("failed to install {} tool(s)", install_err.len()));
	}
	messages.extend(index_err.map(|error| error.to_string()));
	messages.extend(generate_err.map(|error| error.to_string()));
	if messages.is_empty() { Ok(()) } else { Err(messages.join("\n").into()) }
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
	let rust_backend = Arc::new(RustBackend::new(http.clone(), RustOptions::from_process()));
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
		let rust_backend = Arc::clone(&rust_backend);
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
					Identity::Rust(identity) => rust_backend.resolve(identity).await.map(LockedTool::Rust).map_err(Error::from),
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

fn _progress_bar(missing: &BTreeMap<Installer, Vec<(&PathBuf, &LockedTool)>>) -> (Arc<progress::ProgressBar>, BTreeMap<Installer, usize>) {
	let labels = missing.values().flatten().map(|(_, tool)| tool.to_string()).collect::<Vec<_>>();
	let bar = Arc::new(progress::ProgressBar::new(labels));
	let mut start = 0;
	let mut offsets = BTreeMap::new();
	for (installer, tools) in missing {
		// shift each installer's rows past the earlier installers
		offsets.insert(*installer, start);
		start += tools.len();
	}
	(bar, offsets)
}

#[allow(clippy::too_many_arguments)]
async fn _install<'a>(
	installer: Installer,
	tools: &[(&'a PathBuf, &'a LockedTool)],
	catalog: &Catalog<'a>,
	http: &Client,
	semaphore: &Arc<Semaphore>,
	pool: &Arc<ThreadPool>,
	downloads_dir: &Path,
	tools_dir: &Path,
	bar: &Arc<progress::ProgressBar>,
	offset: usize,
) -> Vec<Result<(), Error>> {
	let target = catalog.target();
	let bar = Arc::clone(bar);
	match installer {
		Installer::Archive => {
			let progress: archive::ArchiveProgressFn = Arc::new(move |event| {
				bar.record(progress::ProgressEvent {
					index: offset + event.index,
					component: None,
					stage: match event.stage {
						archive::ArchiveStage::Download => progress::Stage::Download,
						archive::ArchiveStage::Extract => progress::Stage::Extract,
					},
					subject: String::new(),
					done: event.done,
					total: event.total,
					finished: event.finished,
				})
			});
			archive::install_parallel(tools, target, http, semaphore, pool, downloads_dir, tools_dir, progress).await
		}
		Installer::Rustup => {
			let progress: rust::RustProgressFn = Arc::new(move |event| {
				bar.record(progress::ProgressEvent {
					index: offset + event.index,
					component: event.component,
					stage: match event.stage {
						rust::RustStage::Download => progress::Stage::Download,
						rust::RustStage::Extract => progress::Stage::Extract,
						rust::RustStage::Install => progress::Stage::Install,
					},
					subject: String::new(),
					done: event.done,
					total: event.total,
					finished: event.finished,
				})
			});
			let no_env = BTreeMap::new();
			let tools: Vec<(&LockedTool, &BTreeMap<String, String>)> = tools
				.iter()
				.map(|&(lock_path, tool)| {
					let requests = catalog.requests_for(lock_path, tool.identity());
					(tool, requests.first().map_or(&no_env, |request| &request.env))
				})
				.collect();
			RustBackend::new(http.clone(), RustOptions::from_process())
				.install_toolchains(&tools, target, semaphore, pool, downloads_dir, tools_dir, progress)
				.await
				.into_iter()
				.map(|result| result.map_err(Into::into))
				.collect()
		}
	}
}

fn _update_lock_entries(locks: &mut Locks, unpinned: &[(Identity, Vec<&ToolRequest>)], resolved: &[Result<LockedTool, Error>], requests: &[ToolRequest]) {
	for ((_, tool_requests), result) in unpinned.iter().zip(resolved) {
		// a tool requested by several configs is written to each of their locks
		if let Ok(entry) = result {
			for request in tool_requests {
				locks.upsert(&request.lock_path, entry.clone());
			}
		}
	}
	// prune entries no longer requested by the config that owns the lock
	let requested: HashSet<(&PathBuf, Identity)> = requests.iter().map(|request| (&request.lock_path, request.tool.identity())).collect();
	locks.retain(|path, tool| requested.contains(&(path, tool.identity())));
}

fn _missing_installs<'a>(catalog: &Catalog<'a>, writable_locks: &[&'a PathBuf], tools_dir: &Path) -> BTreeMap<Installer, Vec<(&'a PathBuf, &'a LockedTool)>> {
	let target = catalog.target();
	let mut seen = HashSet::new();
	let mut missing: BTreeMap<Installer, Vec<(&'a PathBuf, &'a LockedTool)>> = BTreeMap::new();
	for &lock_path in writable_locks {
		let Some(lock) = catalog.locks().lock(lock_path) else {
			continue;
		};
		for tool in &lock.tools {
			let install_path = tool.install_path(target);
			let installer = tool.installer();
			// rust entries share one folder, so the duplicate check would keep only the first
			if installer == Installer::Archive && !seen.insert(install_path.clone()) {
				continue;
			}
			let installed = match tool {
				LockedTool::Rust(lock) => rust::toolchain_installed(&tools_dir.join(&install_path), lock, target),
				_ => tools_dir.join(&install_path).exists(),
			};
			if !installed {
				missing.entry(installer).or_default().push((lock_path, tool));
			}
		}
	}
	missing
}

#[cfg(test)]
mod missing_installs_tests {
	use std::collections::BTreeMap;
	use std::path::PathBuf;

	use tempfile::TempDir;

	use super::*;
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
		let lock_path = PathBuf::from("outpost.lock");
		let catalog = Catalog::new(LockTarget::X86_64LinuxGnu, &locks, &[]);
		let missing = _missing_installs(&catalog, &[&lock_path], tools.path());
		assert!(missing.is_empty());
	}

	#[test]
	fn treats_tool_with_existing_directory_as_installed() {
		let tools = _tools_dir(&["github_owner_repo/1.2.3"]);
		let locks = _locks(vec![_locked("1.2.3", "v1.2.3", Vec::new())]);
		let lock_path = PathBuf::from("outpost.lock");
		let catalog = Catalog::new(LockTarget::X86_64LinuxGnu, &locks, &[]);
		let missing = _missing_installs(&catalog, &[&lock_path], tools.path());
		assert!(missing.is_empty());
	}

	#[test]
	fn treats_tool_with_missing_directory_as_not_installed() {
		let tools = _tools_dir(&[]);
		let locks = _locks(vec![_locked("1.2.3", "v1.2.3", Vec::new())]);
		let lock_path = PathBuf::from("outpost.lock");
		let catalog = Catalog::new(LockTarget::X86_64LinuxGnu, &locks, &[]);
		let missing = _missing_installs(&catalog, &[&lock_path], tools.path());
		assert_eq!(missing[&Installer::Archive].len(), 1);
	}

	#[test]
	fn treats_mixed_batch_as_partially_missing() {
		let tools = _tools_dir(&["github_owner_repo/1.2.3"]);
		let locks = _locks(vec![_locked("1.2.3", "v1.2.3", Vec::new()), _locked("2.0.0", "v2.0.0", Vec::new())]);
		let lock_path = PathBuf::from("outpost.lock");
		let catalog = Catalog::new(LockTarget::X86_64LinuxGnu, &locks, &[]);
		let missing = _missing_installs(&catalog, &[&lock_path], tools.path());
		assert_eq!(missing[&Installer::Archive].len(), 1);
		assert_eq!(missing[&Installer::Archive][0].1.version(), "v2.0.0");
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
			env: Default::default(),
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
		_update_lock_entries(&mut locks, &_unpinned(&requests), &_resolved(&requests, "v1.2.3"), &requests);
		let expected = [_locked("owner/repo", "", "1.0.0", "v1.2.3", vec![_asset(TARGET)])];
		assert_eq!(locks.iter().next().unwrap().1.tools, expected);
	}

	#[test]
	fn locks_newer_tag_replacing_older() {
		let mut locks = _locks(Vec::new());
		let requests = [_request("owner/repo", "", "latest")];
		// add the older entry first so replacing it checks its index
		_update_lock_entries(&mut locks, &_unpinned(&requests), &_resolved(&requests, "v1.0.0"), &requests);
		_update_lock_entries(&mut locks, &_unpinned(&requests), &_resolved(&requests, "v2.0.0"), &requests);
		let expected = [_locked("owner/repo", "", "latest", "v2.0.0", vec![_asset(TARGET)])];
		assert_eq!(locks.iter().next().unwrap().1.tools, expected);
	}

	#[test]
	fn locks_requests_separately() {
		let cli = _locked("owner/repo", "cli/", "1", "cli/v1.0.0", Vec::new());
		let mut locks = _locks(vec![cli.clone()]);
		// the cli request is already locked so only the other one is resolved
		let requests = [_request("owner/repo", "cli/", "1"), _request("owner/repo", "", "1.0.0")];
		_update_lock_entries(&mut locks, &_unpinned(&requests[1..]), &_resolved(&requests[1..], "v1.0.0"), &requests);
		let expected = [cli, _locked("owner/repo", "", "1.0.0", "v1.0.0", vec![_asset(TARGET)])];
		assert_eq!(locks.iter().next().unwrap().1.tools, expected);
	}

	#[test]
	fn locks_unrelated_tools() {
		let other = _locked("other/repo", "", "1.0.0", "v1.0.0", Vec::new());
		let mut locks = _locks(vec![other.clone()]);
		// the other request is already locked so only owner/repo is resolved
		let requests = [_request("other/repo", "", "1.0.0"), _request("owner/repo", "", "1.0.0")];
		_update_lock_entries(&mut locks, &_unpinned(&requests[1..]), &_resolved(&requests[1..], "v1.0.0"), &requests);
		let expected = [other, _locked("owner/repo", "", "1.0.0", "v1.0.0", vec![_asset(TARGET)])];
		assert_eq!(locks.iter().next().unwrap().1.tools, expected);
	}

	#[test]
	fn locks_duplicate_requests() {
		let mut locks = _locks(Vec::new());
		let requests = [_request("owner/repo", "", "latest"), _request("owner/repo", "", "1.0.0")];
		_update_lock_entries(&mut locks, &_unpinned(&requests), &_resolved(&requests, "v1.0.0"), &requests);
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
		_update_lock_entries(&mut locks, &[], &[], &[request]);
		assert_eq!(locks.tool(&system, &entry.identity()), None);
		assert_eq!(locks.tool(&project, &entry.identity()), Some(&entry));
	}
}
