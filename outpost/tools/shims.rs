use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::OsStr;
use std::fmt;
use std::path::{Component, Path, PathBuf};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

use super::catalog::{Catalog, InstallItem};
use super::lock::{LockTarget, LockedTool, PypiLock};
use super::tool_request::{RequestedTool, ToolRequest};
use crate::backend::{aqua, pypi};
use crate::config::state::{AquaShim, GithubShim, IndexedBinaries, JavaShim, NodeShim, NpmShim, PypiShim, PythonShim, RustShim, ShimEntry, State, StateError};
use crate::tools::candidates;

#[cfg(windows)]
mod windows_import {
	pub(super) use std::os::windows::fs::OpenOptionsExt;
}

#[cfg(not(windows))]
mod unix_import {
	pub(super) use std::os::unix::fs::PermissionsExt;
}

#[cfg(not(windows))]
use unix_import::*;
#[cfg(windows)]
use windows_import::*;

pub(crate) fn index_binaries_at(state: &mut State, catalog: &Catalog<'_>, install_paths: Option<&[PathBuf]>, tools_dir: &Path) -> Result<(), ShimError> {
	let installs = _stale_installs(state, catalog, install_paths);
	let mut walks = Vec::new();
	for install in &installs {
		let search_paths = match install.items[0].locked_tool {
			LockedTool::Aqua(_) => &[], // the lock lists the files, so there is nothing to search
			_ => install.search_paths.as_slice(),
		};
		walks.push((install.path, search_paths));
	}
	let found = candidates::find_binaries_by_tool(tools_dir, &walks)?;
	for (install, binaries) in installs.into_iter().zip(found) {
		// a missing install directory has nothing to index
		let Some(binaries) = binaries else {
			continue;
		};
		let binaries = _expose_binaries(&install, tools_dir, catalog.target(), binaries)?;
		let indexed = IndexedBinaries { binaries, ..install.indexed };
		state.binaries.insert(install.path.to_path_buf(), indexed);
	}
	Ok(())
}

struct StaleInstall<'a> {
	path: &'a Path,
	items: &'a [InstallItem<'a>],
	search_paths: Vec<&'a Path>,
	expose: Option<Vec<(&'a ToolRequest, &'a str)>>,
	indexed: IndexedBinaries,
}

// installs that are included by the filter, have no index or have changed options
fn _stale_installs<'a>(state: &State, catalog: &'a Catalog<'_>, install_paths: Option<&[PathBuf]>) -> Vec<StaleInstall<'a>> {
	let filter: Option<HashSet<_>> = install_paths.map(|install_paths| install_paths.iter().collect());
	let mut stale = Vec::new();
	for (path, items) in catalog.installs() {
		let requests: Vec<_> = items.iter().flat_map(|item| &item.requests).copied().collect();
		let search_paths = _search_paths(&requests);
		let expose = _expose(&requests);
		let indexed = IndexedBinaries::new(&search_paths, expose.as_deref());
		let is_included = filter.as_ref().is_none_or(|filter| filter.contains(path)); // no filter includes every install
		let is_changed = state
			.binaries
			.get(path)
			.is_none_or(|stored| stored.search_paths != indexed.search_paths || stored.expose != indexed.expose);
		let is_aqua = matches!(items[0].locked_tool, LockedTool::Aqua(_)); // always indexed because the lock can change and nothing is searched
		if is_included || is_changed || is_aqua {
			stale.push(StaleInstall {
				path,
				items,
				search_paths,
				expose,
				indexed,
			});
		}
	}
	stale
}

fn _search_paths<'a>(requests: &[&'a ToolRequest]) -> Vec<&'a Path> {
	let mut search_paths = Vec::new();
	// an install shared by several requests is searched under every path any of them lists
	for request in requests {
		search_paths.extend(request.tool.search_paths().iter().map(PathBuf::as_path)); // duplicates are fine since the walk skips visited directories
	}
	// a locked install with no request falls back to the install root
	if search_paths.is_empty() {
		search_paths.push(Path::new(""));
	}
	search_paths
}

fn _expose<'a>(requests: &[&'a ToolRequest]) -> Option<Vec<(&'a ToolRequest, &'a str)>> {
	// a request without a list neither contributes nor clears the list
	let mut specified = false;
	let mut patterns = Vec::new();
	for &request in requests {
		let Some(expose) = request.tool.expose() else {
			continue;
		};
		specified = true;
		patterns.extend(expose.iter().map(|pattern| (request, pattern.as_str())));
	}
	specified.then_some(patterns)
}

fn _expose_binaries(install: &StaleInstall<'_>, tools_dir: &Path, target: LockTarget, mut binaries: Vec<PathBuf>) -> Result<Vec<PathBuf>, ShimError> {
	let expose = install.expose.as_deref();
	match install.items[0].locked_tool {
		// the binaries come from the lock instead of the search
		LockedTool::Aqua(_) => {
			_expose_aqua_binaries(install, target, &mut binaries)?;
		}
		// a missing list keeps every binary and an empty list keeps none
		LockedTool::Github(_) => {
			if let Some(patterns) = expose {
				_expose_matching_binaries(patterns, &mut binaries)?;
			}
		}
		// an empty or missing list keeps only the tool's own binaries
		LockedTool::Pypi(lock) => {
			_expose_pypi_binaries(lock, &tools_dir.join(install.path), expose.unwrap_or_default(), &mut binaries)?;
		}
		LockedTool::Java(_) | LockedTool::Node(_) | LockedTool::Npm(_) | LockedTool::Python(_) | LockedTool::Rust(_) => {}
	}
	Ok(binaries)
}

fn _expose_matching_binaries(patterns: &[(&ToolRequest, &str)], binaries: &mut Vec<PathBuf>) -> Result<(), ShimError> {
	let mut builder = GlobSetBuilder::new();
	for (_, pattern) in patterns {
		// '*' stays within one path segment, '**' crosses them
		builder.add(GlobBuilder::new(pattern).literal_separator(true).build().map_err(ShimError::Expose)?);
	}
	let globset = builder.build().map_err(ShimError::Expose)?;
	let mut matched = vec![false; patterns.len()];
	let mut unmatched = matched.len();
	let mut hits = Vec::new();
	binaries.retain(|binary| {
		// stop collecting indices once every pattern has matched
		if unmatched == 0 {
			return globset.is_match(binary);
		}
		// use matches_into only while a pattern is unseen because it checks every pattern
		globset.matches_into(binary, &mut hits);
		for &index in &hits {
			if !matched[index] {
				matched[index] = true;
				unmatched -= 1;
			}
		}
		!hits.is_empty()
	});
	let mut warned = HashSet::new();
	for ((request, pattern), is_matched) in patterns.iter().zip(&matched) {
		if *is_matched {
			continue;
		}
		let identity = request.tool.identity();
		if warned.insert((request.config_path.clone(), identity.clone(), *pattern)) {
			eprintln!("warning: no binary matches '{pattern}' in {identity}\n  from {}", request.config_path.display());
		}
	}
	Ok(())
}

fn _expose_aqua_binaries(install: &StaleInstall<'_>, target: LockTarget, binaries: &mut Vec<PathBuf>) -> Result<(), ShimError> {
	// locks that share an install can list different commands
	let mut files = BTreeMap::new();
	for item in install.items {
		if let LockedTool::Aqua(lock) = item.locked_tool {
			files.extend(aqua::tool_binaries(lock, target));
		}
	}
	// patterns match command names such as gh, not file paths such as bin/gh
	let mut commands: Vec<PathBuf> = files.keys().cloned().collect();
	if let Some(patterns) = &install.expose {
		_expose_matching_binaries(patterns, &mut commands)?;
	}
	*binaries = commands.iter().map(|command| files[command].clone()).collect();
	Ok(())
}

fn _expose_pypi_binaries(lock: &PypiLock, install_dir: &Path, packages: &[(&ToolRequest, &str)], binaries: &mut Vec<PathBuf>) -> Result<(), ShimError> {
	let names: Vec<&str> = packages.iter().map(|(_, package)| *package).collect();
	let tool_binaries = pypi::tool_binaries(lock, install_dir, &names)?;
	binaries.retain(|binary| tool_binaries.iter().any(|(_, tool_binary)| tool_binary == binary));
	for (request, package) in packages {
		if !tool_binaries.iter().any(|(name, _)| name == package) {
			let identity = request.tool.identity();
			eprintln!("warning: no binary comes from '{package}' in {identity}\n  from {}", request.config_path.display());
		}
	}
	Ok(())
}

pub(crate) fn index_shims(state: &mut State, catalog: &Catalog<'_>) -> Result<(), ShimError> {
	let index = _index_shims(state, catalog)?;
	state.shims = index.shims;
	if index.conflicts.is_empty() {
		Ok(())
	} else {
		Err(ShimError::Conflict(index.conflicts))
	}
}

pub(crate) fn purge(shims_dir: &Path) -> Result<(), ShimError> {
	let entries = match std::fs::read_dir(shims_dir) {
		Ok(entries) => entries.collect::<Result<Vec<_>, _>>()?,
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
		Err(error) => return Err(error.into()),
	};
	#[cfg(windows)]
	{
		let mut in_use = Vec::new();
		for entry in &entries {
			// only top-level files are probed because the shims directory is flat
			if !entry.file_type()?.is_file() {
				continue;
			}
			let path = entry.path();
			if std::fs::OpenOptions::new().read(true).share_mode(0).open(&path).is_err() {
				in_use.push(path);
			}
		}
		if !in_use.is_empty() {
			return Err(ShimError::InUse(in_use));
		}
	}
	for entry in entries {
		let path = entry.path();
		if entry.file_type()?.is_dir() {
			std::fs::remove_dir_all(path)?;
		} else {
			std::fs::remove_file(path)?;
		}
	}
	Ok(())
}

#[cfg(windows)]
pub(crate) fn generate(state: &State, shims_dir: &Path) -> Result<(), ShimError> {
	let trampoline = std::env::current_exe()?.with_file_name("op_shim.exe");
	let bytes = std::fs::read(&trampoline).map_err(|source| ShimError::Trampoline { path: trampoline, source })?;
	std::fs::create_dir_all(shims_dir)?;
	for name in state.shims.keys() {
		if !_is_plain_file_name(name) {
			continue;
		}
		let target = shims_dir.join(format!("{name}.exe"));
		let size_matches = std::fs::metadata(&target).is_ok_and(|metadata| metadata.len() == bytes.len() as u64);
		if size_matches && std::fs::read(&target).is_ok_and(|existing| existing == bytes) {
			continue;
		}
		let temp = target.with_extension("exe.tmp");
		match std::fs::rename(&target, &temp) {
			Ok(()) => {}
			Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
			Err(error) => return Err(error.into()),
		}
		std::fs::write(&target, &bytes)?;
	}
	Ok(())
}

#[cfg(not(windows))]
pub(crate) fn generate(state: &State, shims_dir: &Path) -> Result<(), ShimError> {
	std::fs::create_dir_all(shims_dir)?;
	const SCRIPT: &str = "#!/bin/sh\nexec op exec -- \"${0##*/}\" \"$@\"\n";
	for name in state.shims.keys() {
		if !_is_plain_file_name(name) {
			continue;
		}
		let target = shims_dir.join(name);
		let size_matches = std::fs::metadata(&target).is_ok_and(|metadata| metadata.len() == SCRIPT.len() as u64);
		if size_matches && std::fs::read_to_string(&target).is_ok_and(|existing| existing == SCRIPT) {
			continue;
		}
		let temp = shims_dir.join(format!("{name}.tmp"));
		match std::fs::rename(&target, &temp) {
			Ok(()) => {}
			Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
			Err(error) => return Err(error.into()),
		}
		std::fs::write(&target, SCRIPT)?;
		std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))?;
	}
	Ok(())
}

struct ShimIndex {
	shims: BTreeMap<String, Vec<ShimEntry>>,
	conflicts: Vec<ShimConflict>,
}

// a shim name comes from a binary name and must be unique across tools
fn _index_shims(state: &State, catalog: &Catalog<'_>) -> Result<ShimIndex, ShimError> {
	let mut shims: BTreeMap<String, Vec<ShimEntry>> = BTreeMap::new();
	let mut conflicts: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
	for (install_path, items) in catalog.installs() {
		let install_path = install_path.as_path();
		let Some(IndexedBinaries { binaries, .. }) = state.binaries.get(install_path) else {
			continue;
		};
		let requests: Vec<_> = items.iter().flat_map(|item| &item.requests).copied().collect();
		let rules = _compile_rename_shims(&requests)?;
		// a version pinned by several lock files gets its shims once, not once per lock
		let mut identities = HashSet::new();
		let mut locked_tools = Vec::new();
		for item in items {
			if identities.insert((item.locked_tool.identity(), item.locked_tool.version())) {
				locked_tools.push(item.locked_tool);
			}
		}
		let mut names: BTreeMap<String, Vec<&PathBuf>> = BTreeMap::new();
		for binary in binaries {
			// windows strips the executable extension and folds case
			let command = if cfg!(windows) { binary.file_stem() } else { binary.file_name() };
			let Some(command) = command.and_then(OsStr::to_str) else {
				continue;
			};
			let name = if cfg!(windows) { command.to_ascii_lowercase() } else { command.to_owned() };
			// aqua patterns match command names such as gh, not file paths such as bin/gh
			let source = match items[0].locked_tool {
				LockedTool::Aqua(_) => Path::new(command),
				_ => binary.as_path(),
			};
			let name = _apply_rename_shims(name, source, rules.as_ref())?;
			names.entry(name).or_default().push(binary);
		}
		for (name, binaries) in names {
			// a name with more than one binary cannot be shimmed unambiguously
			let [binary] = binaries.as_slice() else {
				conflicts
					.entry(name)
					.or_default()
					.extend(binaries.into_iter().map(|binary| install_path.join(binary)));
				continue;
			};
			for &locked in &locked_tools {
				match locked {
					LockedTool::Aqua(lock) => {
						shims.entry(name.clone()).or_default().push(ShimEntry::Aqua(AquaShim {
							identity: lock.identity.clone(),
							install_path: install_path.to_path_buf(),
							binary: binary.to_path_buf(),
						}));
					}
					LockedTool::Github(lock) => {
						shims.entry(name.clone()).or_default().push(ShimEntry::Github(GithubShim {
							identity: lock.identity.clone(),
							install_path: install_path.to_path_buf(),
							binary: binary.to_path_buf(),
						}));
					}
					LockedTool::Java(lock) => {
						shims.entry(name.clone()).or_default().push(ShimEntry::Java(JavaShim {
							identity: lock.identity.clone(),
							install_path: install_path.to_path_buf(),
							binary: binary.to_path_buf(),
						}));
					}
					LockedTool::Node(lock) => {
						shims.entry(name.clone()).or_default().push(ShimEntry::Node(NodeShim {
							identity: lock.identity.clone(),
							install_path: install_path.to_path_buf(),
							binary: binary.to_path_buf(),
						}));
					}
					LockedTool::Npm(lock) => {
						shims.entry(name.clone()).or_default().push(ShimEntry::Npm(NpmShim {
							identity: lock.identity.clone(),
							install_path: install_path.to_path_buf(),
							binary: binary.to_path_buf(),
						}));
					}
					LockedTool::Python(lock) => {
						shims.entry(name.clone()).or_default().push(ShimEntry::Python(PythonShim {
							identity: lock.identity.clone(),
							install_path: install_path.to_path_buf(),
							binary: binary.to_path_buf(),
						}));
					}
					LockedTool::Pypi(lock) => {
						shims.entry(name.clone()).or_default().push(ShimEntry::Pypi(PypiShim {
							identity: lock.identity.clone(),
							install_path: install_path.to_path_buf(),
							binary: binary.to_path_buf(),
						}));
					}
					LockedTool::Rust(lock) => {
						shims.entry(name.clone()).or_default().push(ShimEntry::Rust(RustShim {
							identity: lock.identity.clone(),
							version: lock.version.clone(),
							install_path: install_path.to_path_buf(),
							binary: binary.to_path_buf(),
						}));
					}
				}
			}
		}
	}
	// a name conflicts only when different tools provide it
	// versions of one tool may keep it at different paths and exec picks the right one at run time
	for (name, entries) in &shims {
		// a name provided by more than one family cannot be shimmed unambiguously
		let mut families: HashSet<String> = HashSet::new();
		for entry in entries {
			families.insert(entry.identity().family_key());
		}
		if families.len() > 1 || conflicts.contains_key(name) {
			conflicts
				.entry(name.clone())
				.or_default()
				.extend(entries.iter().map(|entry| entry.install_path().join(entry.binary())));
		}
	}
	let conflicts: Vec<ShimConflict> = conflicts.into_iter().map(|(name, paths)| ShimConflict { name, paths }).collect();
	// conflicted names never resolve
	for conflict in &conflicts {
		shims.remove(&conflict.name);
	}
	Ok(ShimIndex { shims, conflicts })
}

fn _compile_rename_shims<'a>(requests: &[&'a ToolRequest]) -> Result<Option<(GlobSet, Vec<String>)>, ShimError> {
	// requests sharing an install path contribute one set of rename rules
	let mut pairs: BTreeSet<(&'a str, &'a str)> = BTreeSet::new();
	for request in requests {
		let rename_shims = match &request.tool {
			RequestedTool::Aqua(req) => req.rename_shims.as_ref(),
			RequestedTool::Github(req) => req.rename_shims.as_ref(),
			RequestedTool::Java(_) | RequestedTool::Node(_) | RequestedTool::Npm(_) | RequestedTool::Python(_) | RequestedTool::Pypi(_) | RequestedTool::Rust(_) => {
				None
			}
		};
		let Some(rename_shims) = rename_shims else {
			continue;
		};
		for (source, target) in rename_shims {
			pairs.insert((source.as_str(), target.as_str()));
		}
	}
	if pairs.is_empty() {
		return Ok(None);
	}
	let mut builder = GlobSetBuilder::new();
	let mut targets = Vec::with_capacity(pairs.len());
	for (source, target) in pairs {
		builder.add(GlobBuilder::new(source).literal_separator(true).build().map_err(ShimError::Rename)?);
		// windows shim names are lowercase
		targets.push(if cfg!(windows) { target.to_ascii_lowercase() } else { target.to_owned() });
	}
	Ok(Some((builder.build().map_err(ShimError::Rename)?, targets)))
}

fn _apply_rename_shims(name: String, source: &Path, rules: Option<&(GlobSet, Vec<String>)>) -> Result<String, ShimError> {
	let Some((globset, targets)) = rules else {
		return Ok(name);
	};
	// several rules can match one binary, so keep the distinct targets
	let mut matched = BTreeSet::new();
	for index in globset.matches(source) {
		matched.insert(targets[index].as_str());
	}
	let mut matched = matched.into_iter();
	let Some(target) = matched.next() else {
		return Ok(name);
	};
	// two targets mean the rules rename this binary differently
	let Some(other) = matched.next() else {
		return Ok(target.to_owned());
	};
	let mut conflicts = vec![target.to_owned(), other.to_owned()];
	conflicts.extend(matched.map(str::to_owned));
	Err(ShimError::RenameConflict { name, targets: conflicts })
}

fn _is_plain_file_name(name: &str) -> bool {
	let mut components = Path::new(name).components();
	matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

#[derive(Debug)]
pub(crate) struct ShimConflict {
	pub(crate) name: String,
	pub(crate) paths: Vec<PathBuf>,
}

#[derive(Debug)]
pub(crate) enum ShimError {
	Io(std::io::Error),
	State(StateError),
	Expose(globset::Error),
	Rename(globset::Error),
	RenameConflict {
		name: String,
		targets: Vec<String>,
	},
	Conflict(Vec<ShimConflict>),
	#[cfg(windows)]
	InUse(Vec<PathBuf>),
	#[cfg(windows)]
	Trampoline {
		path: PathBuf,
		source: std::io::Error,
	},
}

impl From<std::io::Error> for ShimError {
	fn from(error: std::io::Error) -> Self {
		Self::Io(error)
	}
}

impl From<StateError> for ShimError {
	fn from(error: StateError) -> Self {
		Self::State(error)
	}
}

impl fmt::Display for ShimError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Io(error) => fmt::Display::fmt(error, f),
			Self::State(error) => fmt::Display::fmt(error, f),
			Self::Expose(error) => write!(f, "invalid expose pattern:\n{error}"),
			Self::Rename(error) => write!(f, "invalid rename_shims pattern:\n{error}"),
			Self::RenameConflict { name, targets } => write!(f, "conflicting rename for '{name}':\n  {}", targets.join("\n  ")),
			Self::Conflict(conflicts) => {
				f.write_str("conflicting binaries, cannot generate shims:")?;
				for conflict in conflicts {
					write!(f, "\n  {}:", conflict.name)?;
					for path in &conflict.paths {
						write!(f, "\n    {}", path.display())?;
					}
				}
				Ok(())
			}
			#[cfg(windows)]
			Self::InUse(paths) => {
				f.write_str("cannot regenerate shims, in use:")?;
				for path in paths {
					write!(f, "\n  {}", path.display())?;
				}
				Ok(())
			}
			#[cfg(windows)]
			Self::Trampoline { path, source } => write!(f, "failed to read trampoline '{}':\n{source}", path.display()),
		}
	}
}

impl std::error::Error for ShimError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		match self {
			Self::Io(error) => Some(error),
			Self::State(error) => Some(error),
			Self::Expose(error) => Some(error),
			Self::Rename(error) => Some(error),
			Self::RenameConflict { .. } => None,
			Self::Conflict(_) => None,
			#[cfg(windows)]
			Self::InUse(_) => None,
			#[cfg(windows)]
			Self::Trampoline { source, .. } => Some(source),
		}
	}
}
