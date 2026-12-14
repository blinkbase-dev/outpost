use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};

use clap::Args;

use crate::backend::npm::NpmError;
use crate::config::state::{ShimEntry, State};
use crate::config::{locate, state};
use crate::tools::candidates;
use crate::tools::lock::{self, LockTarget};
use crate::tools::tool_request::{RequestedTool, ToolRequest};
use crate::tools::tool_spec::{Identity, ToolSpec};

type Error = Box<dyn std::error::Error + Send + Sync>;

pub(crate) fn exec(args: ExecArgs) -> Result<i32, Error> {
	let Some(tool) = args.tool else {
		let mut command = args.command.into_iter();
		let shim = command.next().ok_or("missing binary name after '--'")?;
		let args: Vec<_> = command.collect();
		return exec_shim(shim.as_os_str(), &args);
	};
	exec_tool(&tool, args.command)
}

fn exec_tool(tool: &OsStr, command: Vec<OsString>) -> Result<i32, Error> {
	let cwd = std::env::current_dir()?;
	let paths = locate::locate(&cwd)?;
	let data_dir = paths.data_dir.as_deref().ok_or("no data directory")?;
	let tools_dir = paths.tools_dir.as_deref().ok_or("no tools directory")?;
	let requests = candidates::requests(&paths)?;
	let tool_spec = tool.to_str().ok_or("tool must be valid utf-8")?;
	let spec = ToolSpec::parse(tool_spec)?;
	let Some(request) = requests.iter().find(|req| spec.matches_loosely(&req.tool.identity())) else {
		return Err(format!("'{tool_spec}' is not requested by the current config").into());
	};
	// the winning request is pinned only by its own lock
	let lock = lock::read_unverified(&request.lock_path)?;
	let identity = request.tool.identity();
	let Some(locked) = lock.tools.iter().find(|tool| tool.identity() == identity) else {
		return Err(
			format!(
				"'{tool_spec}' is not installed\n  from {}\nrun 'op install' to install it",
				request.config_path.display()
			)
			.into(),
		);
	};
	let mut command = command.into_iter();
	let binary = command.next().ok_or("missing binary name after '--'")?;
	let binary = binary.to_str().ok_or("binary name must be valid utf-8")?;
	let install_path = locked.install_path(LockTarget::current()?);
	let install_dir = tools_dir.join(&install_path);
	let (state, _) = state::read(data_dir)?;
	// shims pass an install-relative path so same-named binaries do not collide
	let binary_path = Path::new(binary);
	let matches = if binary_path.components().count() > 1 && binary_path.components().all(|component| matches!(component, Component::Normal(_))) {
		vec![install_dir.join(binary_path)]
	} else {
		candidates::find_binaries_cached(
			&install_dir,
			request.tool.search_paths(),
			binary,
			state.binaries.get(&install_path).map(|indexed| indexed.binaries.as_slice()),
		)?
	};
	let path = match matches.as_slice() {
		[path] => path,
		[] => {
			if !install_dir.is_dir() {
				return Err(
					format!(
						"'{tool_spec}' is not installed\n  from {}\nrun 'op install' to install it",
						request.config_path.display()
					)
					.into(),
				);
			}
			return Err(format!("'{binary}' was not found in {} ({})", request.config_path.display(), locked.version()).into());
		}
		paths => {
			let mut message = format!("multiple '{binary}' binaries found in {}:", install_dir.display());
			for path in paths {
				message.push_str(&format!("\n  {}", path.display()));
			}
			return Err(message.into());
		}
	};
	// the backend env is set last so config env cannot move the tool away from its install
	let mut env = request.env.clone();
	env.extend(locked.backend_env(&install_dir));
	let node_bin_dir = _node_bin_dir(request, &requests, &state, tools_dir)?;
	Ok(candidates::run(path, command, &env, node_bin_dir)?)
}

fn exec_shim(shim: &OsStr, args: &[OsString]) -> Result<i32, Error> {
	let shim = resolve_shim(shim)?;
	Ok(candidates::run(&shim.path, args, &shim.env, shim.node_bin_dir?)?)
}

pub(crate) fn resolve_shim(shim_name: &OsStr) -> Result<ResolvedShim, Error> {
	let cwd = std::env::current_dir()?;
	let paths = locate::locate(&cwd)?;
	let data_dir = paths.data_dir.as_deref().ok_or("no data directory")?;
	let tools_dir = paths.tools_dir.as_deref().ok_or("no tools directory")?;
	let name = _shim_name(shim_name)?;
	let (state, _) = state::read(data_dir)?;
	let Some(shims) = state.shims.get(&name) else {
		return Err(format!("no installed tool provides '{name}'").into());
	};
	let requests = candidates::requests(&paths)?;
	let mut shims_map: HashMap<Identity, &ShimEntry> = HashMap::with_capacity(shims.len());
	let mut tools = HashSet::with_capacity(shims.len());
	for shim in shims {
		let identity = shim.identity();
		tools.insert(identity.variant_key());
		// keep the first shim if a state file has duplicates
		shims_map.entry(identity).or_insert(shim);
	}
	// run the binary from the closest config when several installs provide it
	for request in &requests {
		let identity = request.tool.identity();
		let Some(shim) = shims_map.get(&identity) else {
			// the shim exists for another version of this tool
			if tools.contains(&identity.variant_key()) {
				return Err(format!("'{name}' is not installed for '{identity}'\nrun 'op install' to install it").into());
			}
			continue;
		};
		let (install_path, binary) = (shim.install_path(), shim.binary());
		if !install_path.components().all(|component| matches!(component, Component::Normal(_))) {
			return Err(format!("'{name}' has an invalid shim target\nrun 'op shim' to rebuild it").into());
		}
		if !binary.components().all(|component| matches!(component, Component::Normal(_))) {
			return Err(format!("'{name}' has an invalid shim target\nrun 'op shim' to rebuild it").into());
		}
		let path = tools_dir.join(install_path).join(binary);
		if !path.is_file() {
			return Err(format!("'{name}' was not found in {}", tools_dir.join(install_path).display()).into());
		}
		// the backend env is set last so config env cannot move the tool away from its install
		let mut env = request.env.clone();
		env.extend(shim.backend_env(&tools_dir.join(install_path)));
		return Ok(ResolvedShim {
			path,
			env,
			node_bin_dir: _node_bin_dir(request, &requests, &state, tools_dir),
		});
	}
	let mut message = format!("'{name}' is provided by tools that the current config does not request:");
	for shim in shims {
		message.push_str(&format!("\n  {}", shim.identity()));
	}
	Err(message.into())
}

// windows strips an executable extension and lowercases, unix keeps the full file name
#[cfg(windows)]
fn _shim_name(shim: &OsStr) -> Result<String, Error> {
	let path = Path::new(shim);
	// only executable extensions are stripped so dotted names like python3.14t survive
	let is_executable = path
		.extension()
		.and_then(OsStr::to_str)
		.is_some_and(|extension| candidates::EXE_EXTENSIONS.iter().any(|known| extension.eq_ignore_ascii_case(known)));
	let name = if is_executable { path.file_stem() } else { path.file_name() };
	let name = name.and_then(OsStr::to_str).ok_or("invalid shim name")?;
	Ok(name.to_ascii_lowercase())
}

#[cfg(not(windows))]
fn _shim_name(shim: &OsStr) -> Result<String, Error> {
	let name = Path::new(shim).file_name().and_then(OsStr::to_str).ok_or("invalid shim name")?;
	Ok(name.to_owned())
}

// finds node in the config that requests the tool, then in parent configs, then in system configs
fn _node_bin_dir(request: &ToolRequest, requests: &[ToolRequest], state: &State, tools_dir: &Path) -> Result<Option<PathBuf>, Error> {
	if !matches!(request.tool, RequestedTool::Npm(_)) {
		return Ok(None);
	}
	let node = requests
		.iter()
		.skip_while(|other| other.lock_path != request.lock_path)
		.find(|other| matches!(other.tool, RequestedTool::Node(_)))
		.ok_or(NpmError::MissingNode)?;
	let identity = node.tool.identity();
	// take the install path from the node shim to avoid reading the lock
	let shims = state.shims.get("node").map(Vec::as_slice).unwrap_or_default();
	if let Some(shim) = shims.iter().find(|shim| shim.identity() == identity) {
		let binary = shim.install_path().join(shim.binary());
		let path = tools_dir.join(&binary);
		if binary.components().all(|component| matches!(component, Component::Normal(_))) && path.is_file() {
			return Ok(path.parent().map(Path::to_path_buf));
		}
	}
	let config_path = node.config_path.display();
	let message = format!("'{identity}' is not installed\n  from {config_path}\nrun 'op install' to install it");
	Err(message.into())
}

pub(crate) struct ResolvedShim {
	pub(crate) path: PathBuf,
	env: BTreeMap<String, String>,
	node_bin_dir: Result<Option<PathBuf>, Error>, // op which works without node, so only exec returns this error
}

#[derive(Args)]
pub(crate) struct ExecArgs {
	tool: Option<OsString>,
	#[arg(last = true)]
	command: Vec<OsString>,
}
