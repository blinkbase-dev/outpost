use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::future::join_all;
use rayon::{ThreadPool, ThreadPoolBuilder};
use reqwest::Client;
use tokio::runtime::Runtime;
use tokio::sync::Semaphore;

use crate::backend::github::{GithubBackend, GithubOptions};
use crate::backend::java::{JavaBackend, TemurinOptions};
use crate::backend::node::{NodeBackend, NodeOptions};
use crate::backend::npm::{self, NpmBackend};
use crate::backend::python::{PythonBackend, PythonOptions};
use crate::backend::rust::{self, RustBackend, RustOptions};
use crate::config::loader::{self, ConfigFile, ConfigScope};
use crate::config::locate::{self, ConfigPaths};
use crate::config::state::{self, State};
use crate::tools::catalog::Catalog;
use crate::tools::lock::{self, Installer, LockTarget, LockedTool, Locks};
use crate::tools::resolution_cache::ResolutionCache;
use crate::tools::tool_request::{self, RequestedTool, ToolRequest};
use crate::tools::tool_spec::Identity;
use crate::tools::{archive, shims};
use crate::ui::{progress, progress_list};

type Error = Box<dyn std::error::Error + Send + Sync>;

pub(crate) fn install() -> Result<(), Error> {
	let mut session = InstallSession::start()?;
	let requests = tool_request::requests(&session.configs)?;
	// registered configs are only listed so they are never installed or written
	let selected: Vec<&ToolRequest> = requests.iter().filter(|request| request.scope != ConfigScope::Registered).collect();
	// prune entries no longer requested by the config that owns the lock
	let requested: HashSet<(&PathBuf, Identity)> = requests.iter().map(|request| (&request.lock_path, request.tool.identity())).collect();
	session.locks.retain(|path, tool| requested.contains(&(path, tool.identity())));
	// npm tools need node on disk so node goes first
	let has_npm = selected.iter().any(|request| matches!(request.tool, RequestedTool::Npm(_)));
	let (first, rest): (Vec<&ToolRequest>, Vec<&ToolRequest>) = selected
		.into_iter()
		.partition(|request| has_npm && matches!(request.tool, RequestedTool::Node(_)));
	if !first.is_empty() {
		session.resolve(&first)?;
		session.install(&requests, &first);
	}
	if let Err(error) = session.resolve(&rest) {
		// the first tools are already installed so they still get their shims
		if !first.is_empty() {
			session.finish(&requests)?;
		}
		return Err(error);
	}
	session.install(&requests, &rest);
	session.finish(&requests)
}

pub(crate) struct InstallSession {
	_install_lock: File,
	paths: ConfigPaths,
	data_dir: PathBuf,
	downloads_dir: PathBuf,
	tools_dir: PathBuf,
	shims_dir: PathBuf,
	target: LockTarget,
	state: State,
	state_text: Option<String>,
	configs: Vec<ConfigFile>,
	locks: Locks,
	runtime: Runtime,
	http: Client,
	semaphore: Arc<Semaphore>,
	pool: Arc<ThreadPool>,
	installed_paths: Vec<PathBuf>,
	install_errors: Vec<String>,
}

impl InstallSession {
	pub(crate) fn start() -> Result<Self, Error> {
		let cwd = std::env::current_dir()?;
		let paths = locate::locate(&cwd)?;
		let data_dir = paths.data_dir.clone().ok_or("no data directory")?;
		let downloads_dir = paths.downloads_dir.clone().ok_or("no downloads directory")?;
		let tools_dir = paths.tools_dir.clone().ok_or("no tools directory")?;
		let shims_dir = paths.shims_dir.clone().ok_or("no shims directory")?;
		let target = LockTarget::current()?;
		std::fs::create_dir_all(&data_dir)?;
		std::fs::create_dir_all(&downloads_dir)?;
		std::fs::create_dir_all(&tools_dir)?;
		let install_lock = lock::acquire(&data_dir)?;
		let (state, state_text) = state::read(&data_dir)?;
		let configs = loader::load(&paths, &state.registered_paths)?;
		let locks = Locks::read(&configs)?;
		Ok(Self {
			_install_lock: install_lock,
			paths,
			data_dir,
			downloads_dir,
			tools_dir,
			shims_dir,
			target,
			state,
			state_text,
			configs,
			locks,
			runtime: tokio::runtime::Builder::new_multi_thread().enable_all().build()?,
			http: Client::builder().user_agent(concat!("outpost/", env!("CARGO_PKG_VERSION"))).build()?,
			semaphore: Arc::new(Semaphore::new(8)),
			pool: Arc::new(ThreadPoolBuilder::new().build()?),
			installed_paths: Vec::new(),
			install_errors: Vec::new(),
		})
	}

	pub(crate) fn resolve(&mut self, selected: &[&ToolRequest]) -> Result<(), Error> {
		let unpinned = _unpinned_requests(&self.locks, selected);
		let identities: Vec<Identity> = unpinned.iter().map(|(identity, _)| identity.clone()).collect();
		let resolved = if identities.is_empty() {
			Vec::new()
		} else {
			let mut cache = ResolutionCache::load(&self.data_dir, &identities);
			let node_dirs = unpinned.iter().map(|(_, tool_requests)| self._node_dir(&tool_requests[0].lock_path)).collect();
			let envs = unpinned.iter().map(|(_, tool_requests)| tool_requests[0].env.clone()).collect();
			let (list, sink) = _progress_list(&identities);
			let resolving = resolve_parallel(identities, node_dirs, envs, &mut cache, self.http.clone(), sink);
			let resolved = self.runtime.block_on(resolving)?;
			drop(list);
			// print after the progress clears so a redraw cannot erase the warning
			if let Err(error) = cache.flush() {
				eprintln!("warning: {error}");
			}
			resolved
		};
		// write the lock first so a failed resolve or install keeps the resolved entries
		_update_lock_entries(&mut self.locks, &unpinned, &resolved);
		let writable_locks: Vec<&PathBuf> = self
			.configs
			.iter()
			.filter(|config| config.scope != ConfigScope::Registered)
			.map(|config| &config.lock_path)
			.collect();
		self.locks.check()?;
		self.locks.check_urls(&writable_locks)?;
		self.locks.write(&writable_locks)?;
		let resolve_failed = resolved.iter().filter(|result| result.is_err()).count();
		if resolve_failed > 0 {
			state::register_config(&mut self.state, &self.paths.system, &self.paths.project);
			state::write(&self.data_dir, &self.state, self.state_text.as_deref())?;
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
		Ok(())
	}

	// install tools missing from disk and keep their errors for finish
	pub(crate) fn install(&mut self, requests: &[ToolRequest], selected: &[&ToolRequest]) {
		let catalog = Catalog::new(self.target, &self.locks, requests);
		let missing = _missing_installs(&catalog, selected, &self.tools_dir);
		let (bar, offsets) = _progress_bar(&missing);
		let installers = missing
			.iter()
			.map(|(installer, tools)| _install(self, *installer, tools, &catalog, &bar, offsets[installer]));
		let installs = self.runtime.block_on(join_all(installers));
		drop(bar);
		for (&(_, tool), result) in missing.values().flatten().zip(installs.into_iter().flatten()) {
			match result {
				Ok(()) => {
					let install_path = tool.install_path(self.target);
					println!("{tool} {}", self.tools_dir.join(&install_path).display());
					self.installed_paths.push(install_path);
				}
				Err(error) => self.install_errors.push(format!("{tool}: {error}")),
			}
		}
	}

	pub(crate) fn finish(mut self, requests: &[ToolRequest]) -> Result<(), Error> {
		drop(self.runtime);
		// index binaries of new installs and rebuild every shim so config changes apply
		let catalog = Catalog::new(self.target, &self.locks, requests);
		let pinned_installs = catalog.pinned_installs();
		shims::index_binaries_at(&mut self.state, &self.tools_dir, pinned_installs, Some(self.installed_paths.as_slice()))?;
		let index_err = shims::index_shims(&mut self.state, pinned_installs).err();
		state::register_config(&mut self.state, &self.paths.system, &self.paths.project);
		state::write(&self.data_dir, &self.state, self.state_text.as_deref())?;
		let generate_err = shims::generate(&self.state, &self.shims_dir).err();
		let mut messages = self.install_errors;
		if !messages.is_empty() {
			messages.push(format!("failed to install {} tool(s)", messages.len()));
		}
		messages.extend(index_err.map(|error| error.to_string()));
		messages.extend(generate_err.map(|error| error.to_string()));
		if messages.is_empty() { Ok(()) } else { Err(messages.join("\n").into()) }
	}

	// finds node in the lock at lock_path, then in parent config locks, then in system locks
	fn _node_dir(&self, lock_path: &Path) -> Option<PathBuf> {
		let node = self
			.configs
			.iter()
			.filter(|config| config.scope != ConfigScope::Registered)
			.skip_while(|config| config.lock_path != lock_path)
			.filter_map(|config| self.locks.get(&config.lock_path))
			.flat_map(|lock| &lock.tools)
			.find(|tool| matches!(tool, LockedTool::Node(_)))?;
		Some(self.tools_dir.join(node.install_path(self.target)))
	}
}

fn _unpinned_requests<'a>(locks: &Locks, selected: &[&'a ToolRequest]) -> Vec<(Identity, Vec<&'a ToolRequest>)> {
	let mut index: HashMap<Identity, usize> = HashMap::new();
	let mut unpinned: Vec<(Identity, Vec<&'a ToolRequest>)> = Vec::new();
	for &request in selected {
		let identity = request.tool.identity();
		// skip requests with an entry in their own lock so locked entries stay pinned
		if locks.tool(&request.lock_path, &identity).is_some() {
			continue;
		}
		// group by identity so a tool requested by several configs resolves once
		// npm tools are not grouped because each config can use a different node
		match index.get(&identity) {
			Some(&index) if !matches!(identity, Identity::Npm(_)) => unpinned[index].1.push(request),
			_ => {
				index.insert(identity.clone(), unpinned.len());
				unpinned.push((identity, vec![request]));
			}
		}
	}
	unpinned
}

async fn resolve_parallel(
	identities: Vec<Identity>,
	node_dirs: Vec<Option<PathBuf>>,
	envs: Vec<BTreeMap<String, String>>,
	cache: &mut ResolutionCache,
	http: Client,
	progress: ResolveProgressFn,
) -> Result<Vec<Result<LockedTool, Error>>, Error> {
	let mut resolved: Vec<Option<Result<LockedTool, Error>>> = identities.iter().map(|_| None).collect();
	let semaphore = Arc::new(Semaphore::new(8));
	let mut handles = Vec::with_capacity(identities.len());
	let github_options = Arc::new(GithubOptions::from_process());
	let java_backend = Arc::new(JavaBackend::new(http.clone(), TemurinOptions::from_process()?));
	let node_backend = Arc::new(NodeBackend::new(http.clone(), NodeOptions::from_process()?));
	let npm_backend = NpmBackend;
	let python_backend = Arc::new(PythonBackend::new(http.clone(), PythonOptions::from_process()?));
	let rust_backend = Arc::new(RustBackend::new(http.clone(), RustOptions::from_process()?));
	for (index, ((identity, node_dir), env)) in identities.into_iter().zip(node_dirs).zip(envs).enumerate() {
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
						let backend = GithubBackend::new(http, github_options.as_ref().clone().with_api_url(identity.api_url.as_ref()));
						backend.resolve(identity).await.map(LockedTool::Github).map_err(Error::from)
					}
					Identity::Java(identity) => java_backend.resolve(identity).await.map(LockedTool::Java).map_err(Error::from),
					Identity::Node(identity) => node_backend.resolve(identity).await.map(LockedTool::Node).map_err(Error::from),
					Identity::Npm(identity) => npm_backend
						.resolve(identity, node_dir.as_deref(), &env)
						.await
						.map(LockedTool::Npm)
						.map_err(Error::from),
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

async fn _install<'a>(
	session: &InstallSession,
	installer: Installer,
	tools: &[(&'a PathBuf, &'a LockedTool)],
	catalog: &Catalog<'a>,
	bar: &Arc<progress::ProgressBar>,
	offset: usize,
) -> Vec<Result<(), Error>> {
	let bar = Arc::clone(bar);
	let no_env = BTreeMap::new();
	let env = |lock_path: &'a PathBuf, tool: &LockedTool| {
		let requests = catalog.requests_for(lock_path, tool.identity());
		requests.first().map_or(&no_env, |request| &request.env)
	};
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
					unit: progress::Unit::Bytes,
					finished: event.finished,
				})
			});
			archive::install_parallel(
				tools,
				session.target,
				&session.http,
				&session.semaphore,
				&session.pool,
				&session.downloads_dir,
				&session.tools_dir,
				progress,
			)
			.await
		}
		Installer::Npm => {
			let progress: npm::NpmProgressFn = Arc::new(move |event| {
				bar.record(progress::ProgressEvent {
					index: offset + event.index,
					component: None,
					stage: progress::Stage::Install,
					subject: event.package,
					done: event.done,
					total: event.total,
					unit: progress::Unit::Packages,
					finished: event.finished,
				})
			});
			let tools: Vec<(&LockedTool, Option<PathBuf>, &BTreeMap<String, String>)> = tools
				.iter()
				.map(|&(lock_path, tool)| (tool, session._node_dir(lock_path), env(lock_path, tool)))
				.collect();
			NpmBackend
				.install_packages(&tools, session.target, &session.semaphore, &session.tools_dir, progress)
				.await
				.into_iter()
				.map(|result| result.map_err(Into::into))
				.collect()
		}
		Installer::Rustup => {
			let options = match RustOptions::from_process() {
				Ok(options) => options,
				Err(error) => return tools.iter().map(|_| Err(error.to_string().into())).collect(),
			};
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
					unit: progress::Unit::Bytes,
					finished: event.finished,
				})
			});
			let tools: Vec<(&LockedTool, &BTreeMap<String, String>)> = tools.iter().map(|&(lock_path, tool)| (tool, env(lock_path, tool))).collect();
			RustBackend::new(session.http.clone(), options)
				.install_toolchains(
					&tools,
					session.target,
					&session.semaphore,
					&session.pool,
					&session.downloads_dir,
					&session.tools_dir,
					progress,
				)
				.await
				.into_iter()
				.map(|result| result.map_err(Into::into))
				.collect()
		}
	}
}

fn _update_lock_entries(locks: &mut Locks, unpinned: &[(Identity, Vec<&ToolRequest>)], resolved: &[Result<LockedTool, Error>]) {
	for ((_, tool_requests), result) in unpinned.iter().zip(resolved) {
		// a tool requested by several configs is written to each of their locks
		if let Ok(entry) = result {
			for request in tool_requests {
				locks.upsert(&request.lock_path, entry.clone());
			}
		}
	}
}

fn _missing_installs<'a>(catalog: &Catalog<'a>, selected: &[&'a ToolRequest], tools_dir: &Path) -> BTreeMap<Installer, Vec<(&'a PathBuf, &'a LockedTool)>> {
	let target = catalog.target();
	let mut seen = HashSet::new();
	let mut missing: BTreeMap<Installer, Vec<(&'a PathBuf, &'a LockedTool)>> = BTreeMap::new();
	for &request in selected {
		let Some(tool) = catalog.lock_for(&request.lock_path, request.tool.identity()) else {
			continue;
		};
		let install_path = tool.install_path(target);
		let installer = tool.installer();
		// rust entries share one folder, so the duplicate check would keep only the first
		if installer != Installer::Rustup && !seen.insert(install_path.clone()) {
			continue;
		}
		let installed = match tool {
			LockedTool::Rust(lock) => rust::toolchain_installed(&tools_dir.join(&install_path), lock, target),
			_ => tools_dir.join(&install_path).exists(),
		};
		if !installed {
			missing.entry(installer).or_default().push((&request.lock_path, tool));
		}
	}
	missing
}

#[cfg(test)]
mod missing_installs_tests {
	use tempfile::TempDir;

	use super::*;
	use crate::backend::_fixtures::{gh_identity, gh_lock, gh_request, locks};

	fn _tools_dir(install_paths: &[&str]) -> TempDir {
		let dir = tempfile::tempdir().unwrap();
		for install_path in install_paths {
			std::fs::create_dir_all(dir.path().join(install_path)).unwrap();
		}
		dir
	}

	#[test]
	fn treats_shared_install_path_as_installed() {
		let tools = _tools_dir(&["github_owner_repo/1.0.0"]);
		let locks = locks(vec![
			gh_lock(gh_identity("owner/repo", "latest"), "v1.0.0").into(),
			gh_lock(gh_identity("owner/repo", "1.0.0"), "v1.0.0").into(),
		]);
		let requests = [gh_request(gh_identity("owner/repo", "latest")), gh_request(gh_identity("owner/repo", "1.0.0"))];
		let catalog = Catalog::new(LockTarget::X86_64LinuxGnu, &locks, &requests);
		let missing = _missing_installs(&catalog, &[&requests[0], &requests[1]], tools.path());
		assert!(missing.is_empty());
	}

	#[test]
	fn treats_tool_with_existing_directory_as_installed() {
		let tools = _tools_dir(&["github_owner_repo/1.2.3"]);
		let locks = locks(vec![gh_lock(gh_identity("owner/repo", "1.2.3"), "v1.2.3").into()]);
		let requests = [gh_request(gh_identity("owner/repo", "1.2.3"))];
		let catalog = Catalog::new(LockTarget::X86_64LinuxGnu, &locks, &requests);
		let missing = _missing_installs(&catalog, &[&requests[0]], tools.path());
		assert!(missing.is_empty());
	}

	#[test]
	fn treats_tool_with_missing_directory_as_not_installed() {
		let tools = _tools_dir(&[]);
		let locks = locks(vec![gh_lock(gh_identity("owner/repo", "1.2.3"), "v1.2.3").into()]);
		let requests = [gh_request(gh_identity("owner/repo", "1.2.3"))];
		let catalog = Catalog::new(LockTarget::X86_64LinuxGnu, &locks, &requests);
		let missing = _missing_installs(&catalog, &[&requests[0]], tools.path());
		assert_eq!(missing[&Installer::Archive].len(), 1);
	}

	#[test]
	fn treats_mixed_batch_as_partially_missing() {
		let tools = _tools_dir(&["github_owner_repo/1.2.3"]);
		let locks = locks(vec![
			gh_lock(gh_identity("owner/repo", "1.2.3"), "v1.2.3").into(),
			gh_lock(gh_identity("owner/repo", "2.0.0"), "v2.0.0").into(),
		]);
		let requests = [gh_request(gh_identity("owner/repo", "1.2.3")), gh_request(gh_identity("owner/repo", "2.0.0"))];
		let catalog = Catalog::new(LockTarget::X86_64LinuxGnu, &locks, &requests);
		let missing = _missing_installs(&catalog, &[&requests[0], &requests[1]], tools.path());
		assert_eq!(missing[&Installer::Archive].len(), 1);
		assert_eq!(missing[&Installer::Archive][0].1.version(), "v2.0.0");
	}
}

#[cfg(test)]
mod resolve_tests {
	use serde_json::json;
	use wiremock::matchers::{method, path};
	use wiremock::{Mock, MockServer, ResponseTemplate};

	use super::*;
	use crate::backend::_backend::ArchiveFormat;
	use crate::backend::_fixtures::{gh_identity, gh_lock, http, progress_events};
	use crate::tools::lock::GithubAsset;

	fn _identity(api_url: &str, full_name: &str) -> Identity {
		let mut identity = gh_identity(full_name, "latest");
		identity.api_url = Some(api_url.parse().unwrap());
		Identity::Github(identity)
	}

	fn _locked(identity: &Identity, checksum: &str) -> LockedTool {
		let Identity::Github(identity) = identity else {
			unreachable!("the identities are github identities");
		};
		let asset = GithubAsset {
			targets: vec![LockTarget::X86_64LinuxGnu],
			url: String::new(),
			size: 0,
			format: ArchiveFormat::TarGz,
			integrity: format!("sha256:{checksum}"),
		};
		let mut locked = gh_lock(identity.clone(), "v1.0.0");
		locked.assets = vec![asset];
		locked.into()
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
		let (progress, events) = progress_events();
		let resolved = resolve_parallel(identities, vec![None; 3], vec![BTreeMap::new(); 3], &mut cache, http(), progress)
			.await
			.unwrap();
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
	use super::*;
	use crate::backend::_backend::ArchiveFormat;
	use crate::backend::_fixtures::{gh_identity, gh_lock, gh_request, locks};
	use crate::tools::lock::GithubAsset;
	use crate::tools::tool_spec::GithubIdentity;

	const TARGET: LockTarget = LockTarget::X86_64LinuxGnu;

	fn _unpinned(requests: &[ToolRequest]) -> Vec<(Identity, Vec<&ToolRequest>)> {
		requests.iter().map(|request| (request.tool.identity(), vec![request])).collect()
	}

	fn _resolved(requests: &[ToolRequest], tag_name: &str) -> Vec<Result<LockedTool, Error>> {
		let mut resolved = Vec::new();
		for request in requests {
			let RequestedTool::Github(req) = &request.tool else {
				unreachable!("the requests are github requests");
			};
			resolved.push(Ok(_locked(req.identity.clone(), tag_name)));
		}
		resolved
	}

	fn _locked(identity: GithubIdentity, tag_name: &str) -> LockedTool {
		let mut locked = gh_lock(identity, tag_name);
		locked.assets = vec![_asset(TARGET)];
		locked.into()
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
		let mut locks = locks(Vec::new());
		let identity = gh_identity("owner/repo", "1.0.0");
		let requests = [gh_request(identity.clone())];
		_update_lock_entries(&mut locks, &_unpinned(&requests), &_resolved(&requests, "v1.2.3"));
		let expected = [_locked(identity, "v1.2.3")];
		assert_eq!(locks.iter().next().unwrap().1.tools, expected);
	}

	#[test]
	fn locks_newer_tag_replacing_older() {
		let mut locks = locks(Vec::new());
		let identity = gh_identity("owner/repo", "latest");
		let requests = [gh_request(identity.clone())];
		// add the older entry first so replacing it checks its index
		_update_lock_entries(&mut locks, &_unpinned(&requests), &_resolved(&requests, "v1.0.0"));
		_update_lock_entries(&mut locks, &_unpinned(&requests), &_resolved(&requests, "v2.0.0"));
		let expected = [_locked(identity, "v2.0.0")];
		assert_eq!(locks.iter().next().unwrap().1.tools, expected);
	}

	#[test]
	fn locks_requests_separately() {
		let cli_identity = gh_identity("owner/repo", "cli/1");
		let identity = gh_identity("owner/repo", "1.0.0");
		let cli: LockedTool = gh_lock(cli_identity.clone(), "cli/v1.0.0").into();
		let mut locks = locks(vec![cli.clone()]);
		// the cli request is already locked so only the other one is resolved
		let requests = [gh_request(cli_identity), gh_request(identity.clone())];
		_update_lock_entries(&mut locks, &_unpinned(&requests[1..]), &_resolved(&requests[1..], "v1.0.0"));
		let expected = [cli, _locked(identity, "v1.0.0")];
		assert_eq!(locks.iter().next().unwrap().1.tools, expected);
	}

	#[test]
	fn locks_unrelated_tools() {
		let other_identity = gh_identity("other/repo", "1.0.0");
		let identity = gh_identity("owner/repo", "1.0.0");
		let other: LockedTool = gh_lock(other_identity.clone(), "v1.0.0").into();
		let mut locks = locks(vec![other.clone()]);
		// the other request is already locked so only owner/repo is resolved
		let requests = [gh_request(other_identity), gh_request(identity.clone())];
		_update_lock_entries(&mut locks, &_unpinned(&requests[1..]), &_resolved(&requests[1..], "v1.0.0"));
		let expected = [other, _locked(identity, "v1.0.0")];
		assert_eq!(locks.iter().next().unwrap().1.tools, expected);
	}

	#[test]
	fn locks_duplicate_requests() {
		let mut locks = locks(Vec::new());
		let latest = gh_identity("owner/repo", "latest");
		let pinned = gh_identity("owner/repo", "1.0.0");
		let requests = [gh_request(latest.clone()), gh_request(pinned.clone())];
		_update_lock_entries(&mut locks, &_unpinned(&requests), &_resolved(&requests, "v1.0.0"));
		let expected = [_locked(latest, "v1.0.0"), _locked(pinned, "v1.0.0")];
		assert_eq!(locks.iter().next().unwrap().1.tools, expected);
	}
}
