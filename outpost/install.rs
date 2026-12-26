use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::future::join_all;
use rayon::{ThreadPool, ThreadPoolBuilder};
use reqwest::Client;
use tokio::runtime::Runtime;
use tokio::sync::Semaphore;

use crate::backend::aqua::{self, AquaBackend, AquaOptions};
use crate::backend::github::{GithubBackend, GithubOptions};
use crate::backend::java::{JavaBackend, TemurinOptions};
use crate::backend::node::{NodeBackend, NodeOptions};
use crate::backend::npm::{self, NpmBackend};
use crate::backend::pypi::{self, PypiBackend};
use crate::backend::python::{PythonBackend, PythonOptions, PythonVariant};
use crate::backend::rust::{self, RustBackend, RustOptions};
use crate::config::loader::{self, ConfigFile, ConfigScope};
use crate::config::locate::{self, ConfigPaths};
use crate::config::state::{self, State};
use crate::tools::catalog::Catalog;
use crate::tools::lock::{self, AquaLock, Installer, LockTarget, LockedTool, Locks};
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
	// npm tools need node on disk and pypi tools need uv and python, so these go first
	let requirements = BackendRequirements::from(&selected);
	let required: Vec<&ToolRequest> = selected
		.iter()
		.flat_map(|request| requirements[&request.lock_path].required_by(request))
		.collect();
	let (first, rest): (Vec<&ToolRequest>, Vec<&ToolRequest>) = selected.into_iter().partition(|request| required.contains(request));
	session.resolve(&first, &[])?;
	session.install(&requests, &first);
	let rest = session.locate_requirements(&requirements, rest);
	session.resolve(&rest, &[])?;
	session.install(&requests, &rest);
	session.finish(&requests)
}

pub(crate) struct InstallSession {
	_lock: File,
	paths: ConfigPaths,
	data_dir: PathBuf,
	downloads_dir: PathBuf,
	tools_dir: PathBuf,
	shims_dir: PathBuf,
	target: LockTarget,
	state: State,
	state_text: Option<String>,
	pub(crate) configs: Vec<ConfigFile>,
	pub(crate) locks: Locks,
	backend_tools: HashMap<PathBuf, BackendTools>, // by lock path, filled after the first tools are installed
	runtime: Runtime,
	http: Client,
	semaphore: Arc<Semaphore>,
	pool: Arc<ThreadPool>,
	installed_paths: Vec<PathBuf>,
	resolve_errors: Vec<String>,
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
		let lock = lock::acquire(&data_dir)?;
		let (state, state_text) = state::read(&data_dir)?;
		let configs = loader::load(&paths, &state.registered_paths)?;
		let locks = Locks::read(&configs)?;
		Ok(Self {
			_lock: lock,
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
			backend_tools: HashMap::new(),
			runtime: tokio::runtime::Builder::new_multi_thread().enable_all().build()?,
			http: Client::builder().user_agent(concat!("outpost/", env!("CARGO_PKG_VERSION"))).build()?,
			semaphore: Arc::new(Semaphore::new(8)),
			pool: Arc::new(ThreadPoolBuilder::new().build()?),
			installed_paths: Vec::new(),
			resolve_errors: Vec::new(),
			install_errors: Vec::new(),
		})
	}

	pub(crate) fn resolve(&mut self, selected: &[&ToolRequest], upgrades: &[&ToolRequest]) -> Result<(), Error> {
		let (identities, grouped_requests, envs) = self._requests_to_resolve(selected, upgrades);
		let resolved = if identities.is_empty() {
			Vec::new()
		} else {
			let mut cache = ResolutionCache::load(&self.data_dir, &identities);
			let backend_tools = grouped_requests
				.iter()
				.map(|tool_requests| self.backend_tools.get(&tool_requests[0].lock_path).cloned().unwrap_or_default())
				.collect();
			let (list, sink) = _progress_list(&identities);
			let resolving = resolve_parallel(
				identities.clone(),
				backend_tools,
				envs,
				self.http.clone(),
				&self.semaphore,
				&mut cache,
				&self.data_dir,
				sink,
			);
			let resolved = self.runtime.block_on(resolving)?;
			drop(list);
			// print after the progress clears so a redraw cannot erase the warning
			if let Err(error) = cache.flush() {
				eprintln!("warning: {error}");
			}
			resolved
		};
		// write the lock first so a failed resolve or install keeps the resolved entries
		_update_lock_entries(&mut self.locks, &grouped_requests, &resolved);
		let writable_locks = self._writable_locks();
		self.locks.check()?;
		self.locks.check_urls(&writable_locks)?;
		self.locks.write(&writable_locks)?;
		for ((identity, tool_requests), result) in identities.iter().zip(&grouped_requests).zip(&resolved) {
			if let Err(error) = result {
				let mut lines = vec![format!("{identity}: {error}")];
				lines.extend(tool_requests.iter().map(|request| format!("  from {}", request.config_path.display())));
				self.resolve_errors.push(lines.join("\n"));
			}
		}
		Ok(())
	}

	pub(crate) fn install(&mut self, requests: &[ToolRequest], selected: &[&ToolRequest]) {
		// a pypi tool that failed to resolve can still have an entry for another python version
		let resolved: Vec<&ToolRequest> = selected.iter().copied().filter(|request| self._is_resolved(request)).collect();
		let catalog = Catalog::new(self.target, &self.locks, requests);
		let missing = _missing_installs(&catalog, &resolved, &self.tools_dir);
		let (bar, offsets) = _progress_bar(&missing);
		let installers = missing
			.iter()
			.map(|(installer, tools)| self._install(*installer, tools, &catalog, &bar, offsets[installer]));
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
		// new installs have no links yet, and a changed lock can add or change commands of old ones
		for lock in _missing_links(&catalog, &resolved, &self.tools_dir) {
			let install_dir = self.tools_dir.join(aqua::install_path(lock));
			if let Err(error) = aqua::create_links(lock, &install_dir, self.target) {
				self.install_errors.push(format!("aqua:{}@{}: {error}", lock.identity.name, lock.version));
			}
		}
	}

	// locate the installed requirements and skip tools whose requirements failed to resolve
	pub(crate) fn locate_requirements<'a>(
		&mut self,
		requirements: &HashMap<&PathBuf, BackendRequirements>,
		mut selected: Vec<&'a ToolRequest>,
	) -> Vec<&'a ToolRequest> {
		self.backend_tools = requirements
			.iter()
			.map(|(&lock_path, required)| (lock_path.clone(), required.locate(self)))
			.collect();
		selected.retain(|request| {
			let reqs = requirements[&request.lock_path].required_by(request);
			let unresolved_req = reqs.into_iter().find(|req| !self._is_resolved(req));
			if let Some(req) = unresolved_req {
				let (tool, req) = (request.tool.identity(), req.tool.identity());
				let path = request.config_path.display();
				let error = format!("{tool}: skipped because {req} failed to resolve\n  from {path}");
				self.resolve_errors.push(error);
			}
			unresolved_req.is_none()
		});
		selected
	}

	pub(crate) fn finish(mut self, requests: &[ToolRequest]) -> Result<(), Error> {
		for (path, changes) in self.locks.changes(&self._writable_locks()) {
			eprintln!("updated {}", path.display());
			for change in changes {
				eprintln!("  {change}");
			}
		}
		drop(self.runtime);
		// index binaries of new installs and rebuild every shim so config changes apply
		let catalog = Catalog::new(self.target, &self.locks, requests);
		shims::index_binaries_at(&mut self.state, &catalog, Some(self.installed_paths.as_slice()), &self.tools_dir)?;
		let index_err = shims::index_shims(&mut self.state, &catalog).err();
		state::register_config(&mut self.state, &self.paths.system, &self.paths.project);
		state::write(&self.data_dir, &self.state, self.state_text.as_deref())?;
		let generate_err = shims::generate(&self.state, &self.shims_dir).err();
		let mut messages = Vec::new();
		for (action, errors) in [("resolve", self.resolve_errors), ("install", self.install_errors)] {
			if !errors.is_empty() {
				let summary = format!("failed to {action} {} tool(s)", errors.len());
				messages.extend(errors);
				messages.push(summary);
			}
		}
		messages.extend(index_err.map(|error| error.to_string()));
		messages.extend(generate_err.map(|error| error.to_string()));
		if messages.is_empty() { Ok(()) } else { Err(messages.join("\n").into()) }
	}

	// registered configs belong to other projects, so their locks are never written
	fn _writable_locks(&self) -> Vec<&PathBuf> {
		let configs = self.configs.iter().filter(|config| config.scope != ConfigScope::Registered);
		configs.map(|config| &config.lock_path).collect()
	}

	#[allow(clippy::type_complexity)]
	fn _requests_to_resolve<'a>(
		&self,
		selected: &[&'a ToolRequest],
		upgrades: &[&ToolRequest],
	) -> (Vec<Identity>, Vec<Vec<&'a ToolRequest>>, Vec<BTreeMap<String, String>>) {
		let mut index: HashMap<Identity, usize> = HashMap::new();
		let mut identities = Vec::new();
		let mut grouped_requests: Vec<Vec<&'a ToolRequest>> = Vec::new();
		let mut envs = Vec::new();
		for &request in selected {
			if self._is_resolved(request) && !upgrades.contains(&request) {
				continue;
			}
			let identity = request.tool.identity();
			// group by identity so a tool requested by several configs resolves once
			// npm and pypi tools are not grouped because each config can use a different node or python
			match index.get(&identity) {
				Some(&index) if !matches!(identity, Identity::Npm(_) | Identity::Pypi(_)) => grouped_requests[index].push(request),
				_ => {
					index.insert(identity.clone(), grouped_requests.len());
					identities.push(identity);
					grouped_requests.push(vec![request]);
					envs.push(request.env.clone());
				}
			}
		}
		(identities, grouped_requests, envs)
	}

	// a pypi tool is resolved for one python version, so its entry does not count for another one
	fn _is_resolved(&self, request: &ToolRequest) -> bool {
		match self.locks.tool(&request.lock_path, &request.tool.identity()) {
			Some(LockedTool::Pypi(lock)) => {
				let python_version = &self.backend_tools[&request.lock_path].python_version;
				python_version.as_ref().is_none_or(|version| *version == lock.python_version)
			}
			Some(_) => true,
			None => false,
		}
	}

	async fn _install<'a>(
		&self,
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
					self.target,
					&self.http,
					&self.semaphore,
					&self.pool,
					&self.downloads_dir,
					&self.tools_dir,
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
					.map(|&(lock_path, tool)| (tool, self.backend_tools[lock_path].node.clone(), env(lock_path, tool)))
					.collect();
				NpmBackend
					.install_packages(&tools, self.target, &self.semaphore, &self.tools_dir, progress)
					.await
					.into_iter()
					.map(|result| result.map_err(Into::into))
					.collect()
			}
			Installer::Uv => {
				let progress: pypi::PypiProgressFn = Arc::new(move |event| {
					let packages: Vec<_> = event.downloads.into_iter().map(|(name, _)| name).collect();
					bar.record(progress::ProgressEvent {
						index: offset + event.index,
						component: None,
						stage: match event.stage {
							pypi::PypiStage::Download => progress::Stage::Download,
							pypi::PypiStage::Install => progress::Stage::Install,
						},
						subject: packages.join(", "),
						done: event.done,
						total: 0,
						unit: progress::Unit::Bytes,
						finished: event.finished,
					})
				});
				let tools: Vec<_> = tools
					.iter()
					.map(|&(lock_path, tool)| {
						let bt = &self.backend_tools[lock_path];
						(tool, bt.uv.clone(), bt.python.clone(), env(lock_path, tool))
					})
					.collect();
				PypiBackend
					.install_packages(&tools, self.target, &self.semaphore, &self.tools_dir, progress)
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
				RustBackend::new(self.http.clone(), options)
					.install_toolchains(&tools, self.target, &self.semaphore, &self.pool, &self.downloads_dir, &self.tools_dir, progress)
					.await
					.into_iter()
					.map(|result| result.map_err(Into::into))
					.collect()
			}
		}
	}
}

// the node, uv and python requests of a config, inherited from the closest parent when not defined
#[derive(Clone, Copy, Default)]
pub(crate) struct BackendRequirements<'a> {
	node: Option<&'a ToolRequest>,
	uv: Option<&'a ToolRequest>,
	python: Option<&'a ToolRequest>,
}

impl<'a> BackendRequirements<'a> {
	pub(crate) fn from(selected: &[&'a ToolRequest]) -> HashMap<&'a PathBuf, Self> {
		let mut current = Self::default();
		let mut requirements_by_lock_path = HashMap::new();
		// requests are ordered closest config first so the reverse walk lets closer ones replace farther ones
		for &request in selected.iter().rev() {
			match &request.tool {
				RequestedTool::Aqua(req) if req.identity.name == "astral-sh/uv" => current.uv = Some(request),
				RequestedTool::Github(req) if req.identity.full_name == "astral-sh/uv" => current.uv = Some(request),
				RequestedTool::Node(_) => current.node = Some(request),
				RequestedTool::Python(req) if req.identity.variant == PythonVariant::Default => current.python = Some(request),
				_ => {}
			}
			// each request overwrites the entry of its config
			requirements_by_lock_path.insert(&request.lock_path, current);
		}
		requirements_by_lock_path
	}

	// the requests that must be installed before a tool can be resolved
	pub(crate) fn required_by(&self, request: &ToolRequest) -> Vec<&'a ToolRequest> {
		match request.tool {
			RequestedTool::Npm(_) => self.node.into_iter().collect(),
			RequestedTool::Pypi(_) => self.uv.into_iter().chain(self.python).collect(),
			_ => Vec::new(),
		}
	}

	// find the install folders of the requests through their lock entries
	fn locate(&self, session: &InstallSession) -> BackendTools {
		let mut bt = BackendTools::default();
		for request in [self.node, self.uv, self.python].into_iter().flatten() {
			let Some(tool) = session.locks.tool(&request.lock_path, &request.tool.identity()) else {
				continue;
			};
			let install_dir = session.tools_dir.join(tool.install_path(session.target));
			match tool {
				LockedTool::Aqua(lock) => {
					let binaries = aqua::tool_binaries(lock, session.target);
					bt.uv = binaries
						.get(Path::new("uv"))
						.and_then(|binary| install_dir.join(binary).parent().map(Path::to_path_buf));
				}
				LockedTool::Github(_) => {
					bt.uv = Some(install_dir);
				}
				LockedTool::Node(_) => {
					bt.node = Some(install_dir);
				}
				LockedTool::Python(lock) => {
					bt.python = Some(install_dir);
					bt.python_version = lock.version.rsplit_once('.').map(|(version, _)| version.to_owned());
				}
				_ => {}
			}
		}
		bt
	}
}

// npm tools need node, pypi tools need uv and python
#[derive(Clone, Default)]
struct BackendTools {
	node: Option<PathBuf>,
	uv: Option<PathBuf>,
	python: Option<PathBuf>,
	python_version: Option<String>, // without the patch number, as in 3.14
}

#[allow(clippy::too_many_arguments)]
async fn resolve_parallel(
	identities: Vec<Identity>,
	backend_tools: Vec<BackendTools>,
	envs: Vec<BTreeMap<String, String>>,
	http: Client,
	semaphore: &Arc<Semaphore>,
	cache: &mut ResolutionCache,
	data_dir: &Path,
	progress: ResolveProgressFn,
) -> Result<Vec<Result<LockedTool, Error>>, Error> {
	let mut resolved: Vec<Option<Result<LockedTool, Error>>> = identities.iter().map(|_| None).collect();
	let mut handles = Vec::with_capacity(identities.len());
	let aqua_backend = Arc::new(AquaBackend::new(http.clone(), AquaOptions::from_process(), data_dir));
	let github_options = Arc::new(GithubOptions::from_process());
	let java_backend = Arc::new(JavaBackend::new(http.clone(), TemurinOptions::from_process()?));
	let node_backend = Arc::new(NodeBackend::new(http.clone(), NodeOptions::from_process()?));
	let npm_backend = NpmBackend;
	let python_backend = Arc::new(PythonBackend::new(http.clone(), PythonOptions::from_process()?));
	let pypi_backend = PypiBackend;
	let rust_backend = Arc::new(RustBackend::new(http.clone(), RustOptions::from_process()?));
	for (index, ((identity, bt), env)) in identities.into_iter().zip(backend_tools).zip(envs).enumerate() {
		if let Some(resolution) = cache.get(&identity) {
			// a cache hit starts and finishes at once
			progress(progress_list::ProgressEvent {
				index,
				stage: progress_list::Stage::Resolve,
				done: false,
			});
			progress(progress_list::ProgressEvent {
				index,
				stage: progress_list::Stage::Resolve,
				done: true,
			});
			resolved[index] = Some(Ok(resolution));
			continue;
		}
		let semaphore = Arc::clone(semaphore);
		let http = http.clone();
		let aqua_backend = Arc::clone(&aqua_backend);
		let github_options = Arc::clone(&github_options);
		let java_backend = Arc::clone(&java_backend);
		let node_backend = Arc::clone(&node_backend);
		let python_backend = Arc::clone(&python_backend);
		let rust_backend = Arc::clone(&rust_backend);
		let progress = Arc::clone(&progress);
		handles.push(tokio::spawn(async move {
			let permit = semaphore.acquire_owned().await;
			// start on either outcome so every finish has a start
			progress(progress_list::ProgressEvent {
				index,
				stage: progress_list::Stage::Resolve,
				done: false,
			});
			let result = match permit {
				Ok(_permit) => match &identity {
					Identity::Aqua(identity) => aqua_backend.resolve(identity).await.map(LockedTool::Aqua).map_err(Error::from),
					Identity::Github(identity) => {
						let backend = GithubBackend::new(http, github_options.as_ref().clone().with_api_url(identity.api_url.as_ref()));
						backend.resolve(identity).await.map(LockedTool::Github).map_err(Error::from)
					}
					Identity::Java(identity) => java_backend.resolve(identity).await.map(LockedTool::Java).map_err(Error::from),
					Identity::Node(identity) => node_backend.resolve(identity).await.map(LockedTool::Node).map_err(Error::from),
					Identity::Npm(identity) => npm_backend
						.resolve(identity, bt.node.as_deref(), &env)
						.await
						.map(LockedTool::Npm)
						.map_err(Error::from),
					Identity::Python(identity) => python_backend.resolve(identity).await.map(LockedTool::Python).map_err(Error::from),
					Identity::Pypi(identity) => pypi_backend
						.resolve(identity, bt.uv.as_deref(), bt.python.as_deref(), bt.python_version.as_deref(), &env)
						.await
						.map(LockedTool::Pypi)
						.map_err(Error::from),
					Identity::Rust(identity) => rust_backend.resolve(identity).await.map(LockedTool::Rust).map_err(Error::from),
				},
				Err(error) => Err(error.into()),
			};
			progress(progress_list::ProgressEvent {
				index,
				stage: progress_list::Stage::Resolve,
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

type ResolveProgressFn = Arc<dyn Fn(progress_list::ProgressEvent) + Send + Sync>;

fn _progress_list(identities: &[Identity]) -> (Arc<progress_list::ProgressList>, ResolveProgressFn) {
	let labels = identities.iter().map(Identity::to_string).collect::<Vec<_>>();
	let list = Arc::new(progress_list::ProgressList::new(labels));
	let sink: ResolveProgressFn = {
		let list = Arc::clone(&list);
		Arc::new(move |event| list.record(event))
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

fn _update_lock_entries(locks: &mut Locks, grouped_requests: &[Vec<&ToolRequest>], resolved: &[Result<LockedTool, Error>]) {
	for (tool_requests, result) in grouped_requests.iter().zip(resolved) {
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

// installed aqua tools with missing, outdated or non-executable command links
fn _missing_links<'a>(catalog: &Catalog<'a>, selected: &[&ToolRequest], tools_dir: &Path) -> Vec<&'a AquaLock> {
	let mut missing = Vec::new();
	for request in selected {
		let Some(LockedTool::Aqua(lock)) = catalog.lock_for(&request.lock_path, request.tool.identity()) else {
			continue;
		};
		let install_dir = tools_dir.join(aqua::install_path(lock));
		if install_dir.exists() && !aqua::has_links(lock, &install_dir, catalog.target()) {
			missing.push(lock);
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
mod missing_links_tests {
	use super::*;
	use crate::backend::_fixtures::{aqua_lock, aqua_request, locks};

	#[test]
	fn finds_installed_tools_with_missing_links() {
		let tools = tempfile::tempdir().unwrap();
		let files = [("tool", "tool"), ("toolx", "tool")];
		let linked = aqua_lock("owner/linked", &files);
		let unlinked = aqua_lock("owner/unlinked", &files);
		let not_installed = aqua_lock("owner/not-installed", &files);
		for lock in [&linked, &unlinked] {
			let install_dir = tools.path().join(aqua::install_path(lock));
			std::fs::create_dir_all(&install_dir).unwrap();
			std::fs::write(install_dir.join("tool"), b"binary").unwrap();
		}
		aqua::create_links(&linked, &tools.path().join(aqua::install_path(&linked)), LockTarget::X86_64LinuxGnu).unwrap();
		let requests = [&linked, &unlinked, &not_installed].map(|lock| aqua_request(lock.identity.clone()));
		let selected: Vec<_> = requests.iter().collect();
		let locks = locks([&linked, &unlinked, &not_installed].map(|lock| LockedTool::Aqua(lock.clone())).to_vec());
		let catalog = Catalog::new(LockTarget::X86_64LinuxGnu, &locks, &requests);
		assert_eq!(_missing_links(&catalog, &selected, tools.path()), [&unlinked]);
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
		let resolved = resolve_parallel(
			identities,
			vec![BackendTools::default(); 3],
			vec![BTreeMap::new(); 3],
			http(),
			&Arc::new(Semaphore::new(8)),
			&mut cache,
			data_dir.path(),
			progress,
		)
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

	fn _grouped_requests(requests: &[ToolRequest]) -> Vec<Vec<&ToolRequest>> {
		requests.iter().map(|request| vec![request]).collect()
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
		_update_lock_entries(&mut locks, &_grouped_requests(&requests), &_resolved(&requests, "v1.2.3"));
		let expected = [_locked(identity, "v1.2.3")];
		assert_eq!(locks.iter().next().unwrap().1.tools, expected);
	}

	#[test]
	fn locks_newer_tag_replacing_older() {
		let mut locks = locks(Vec::new());
		let identity = gh_identity("owner/repo", "latest");
		let requests = [gh_request(identity.clone())];
		// add the older entry first so replacing it checks its index
		_update_lock_entries(&mut locks, &_grouped_requests(&requests), &_resolved(&requests, "v1.0.0"));
		_update_lock_entries(&mut locks, &_grouped_requests(&requests), &_resolved(&requests, "v2.0.0"));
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
		_update_lock_entries(&mut locks, &_grouped_requests(&requests[1..]), &_resolved(&requests[1..], "v1.0.0"));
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
		_update_lock_entries(&mut locks, &_grouped_requests(&requests[1..]), &_resolved(&requests[1..], "v1.0.0"));
		let expected = [other, _locked(identity, "v1.0.0")];
		assert_eq!(locks.iter().next().unwrap().1.tools, expected);
	}

	#[test]
	fn locks_duplicate_requests() {
		let mut locks = locks(Vec::new());
		let latest = gh_identity("owner/repo", "latest");
		let pinned = gh_identity("owner/repo", "1.0.0");
		let requests = [gh_request(latest.clone()), gh_request(pinned.clone())];
		_update_lock_entries(&mut locks, &_grouped_requests(&requests), &_resolved(&requests, "v1.0.0"));
		let expected = [_locked(latest, "v1.0.0"), _locked(pinned, "v1.0.0")];
		assert_eq!(locks.iter().next().unwrap().1.tools, expected);
	}
}
