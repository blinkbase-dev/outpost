use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::fmt;
use std::path::{Component, Path, PathBuf};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

use super::catalog::{PinnedInstall, PinnedInstalls};
use super::lock::{AquaLock, LockTarget, LockedTool, PypiLock};
use super::tool_request::{RequestedTool, ToolRequest};
use crate::backend::pypi;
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

pub(crate) fn index_binaries_at(
	state: &mut State,
	tools_dir: &Path,
	pinned_installs: &PinnedInstalls<'_>,
	install_paths: Option<&[PathBuf]>,
	target: LockTarget,
) -> Result<(), ShimError> {
	let installs: Vec<_> = pinned_installs.iter().collect();
	let mut indices = BTreeSet::new();
	let mut indices_by_install_path = HashMap::new();
	let mut options = Vec::new();
	let mut search_paths = Vec::new();
	let mut expose_patterns = Vec::new();
	for (index, (install_path, pinned)) in installs.iter().enumerate() {
		indices_by_install_path.insert(*install_path, index);
		let paths = _search_paths(&pinned.requests);
		let expose = _expose_patterns(pinned.requests.iter().copied());
		let indexed = IndexedBinaries::new(&paths, expose.as_deref());
		// installs with no index or changed options are also indexed
		let changed = install_paths.is_some()
			&& state
				.binaries
				.get(*install_path)
				.is_none_or(|stored| stored.search_paths != indexed.search_paths || stored.expose != indexed.expose);
		if changed {
			indices.insert(index);
		}
		options.push(indexed);
		search_paths.push(paths);
		expose_patterns.push(expose);
	}
	// index the given installs or every install when none are given
	match install_paths {
		Some(install_paths) => indices.extend(install_paths.iter().filter_map(|path| indices_by_install_path.get(path).copied())),
		None => indices.extend(0..installs.len()),
	}
	let mut walks = Vec::new();
	for &index in &indices {
		// aqua locks the paths of its binaries, so the walk only checks that its install exists
		let paths = match installs[index].1.locks.first() {
			Some((_, LockedTool::Aqua(_))) => Vec::new(),
			_ => std::mem::take(&mut search_paths[index]),
		};
		walks.push((installs[index].0.as_path(), paths));
	}
	let found = candidates::find_binaries_by_tool(tools_dir, &walks)?;
	for (&index, binaries) in indices.iter().zip(found) {
		// a missing install directory has nothing to index
		let Some(mut binaries) = binaries else {
			continue;
		};
		let (install_path, pinned) = installs[index];
		let expose = &expose_patterns[index];
		match pinned.locks.first() {
			Some((_, LockedTool::Aqua(lock))) => {
				binaries = _aqua_binaries(lock, target, expose.as_deref())?;
			}
			Some((_, LockedTool::Github(_))) => {
				// a missing list keeps every binary and an empty list keeps none
				if let Some(patterns) = expose {
					_expose_binaries(patterns, &mut binaries)?;
				}
			}
			Some((_, LockedTool::Pypi(lock))) => {
				// an empty or missing list keeps only the tool's own binaries
				_expose_pypi_binaries(lock, &tools_dir.join(install_path), expose.as_deref().unwrap_or_default(), &mut binaries)?;
			}
			Some((_, LockedTool::Java(_) | LockedTool::Node(_) | LockedTool::Npm(_) | LockedTool::Python(_) | LockedTool::Rust(_))) | None => {}
		}
		let mut indexed = std::mem::take(&mut options[index]);
		indexed.binaries = binaries;
		state.binaries.insert(install_path.clone(), indexed);
	}
	Ok(())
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

fn _expose_patterns<'a>(requests: impl IntoIterator<Item = &'a ToolRequest>) -> Option<Vec<(&'a ToolRequest, &'a str)>> {
	// a request without a list neither contributes nor clears the list
	let mut specified = false;
	let mut patterns = Vec::new();
	for request in requests {
		let expose = match &request.tool {
			RequestedTool::Aqua(req) => &req.expose,
			RequestedTool::Github(req) => &req.expose,
			RequestedTool::Pypi(req) => &req.expose,
			RequestedTool::Java(_) | RequestedTool::Node(_) | RequestedTool::Npm(_) | RequestedTool::Python(_) | RequestedTool::Rust(_) => continue,
		};
		let Some(expose) = expose else {
			continue;
		};
		specified = true;
		patterns.extend(expose.iter().map(|pattern| (request, pattern.as_str())));
	}
	specified.then_some(patterns)
}

// aqua patterns match command names, which can differ from the file names
fn _aqua_binaries(lock: &AquaLock, target: LockTarget, patterns: Option<&[(&ToolRequest, &str)]>) -> Result<Vec<PathBuf>, ShimError> {
	let Some(asset) = lock.assets.iter().find(|asset| asset.targets.contains(&target)) else {
		return Ok(Vec::new());
	};
	let mut names: Vec<PathBuf> = asset.binaries.keys().map(PathBuf::from).collect();
	// a missing list keeps every binary and an empty list keeps none
	if let Some(patterns) = patterns {
		_expose_binaries(patterns, &mut names)?;
	}
	// dedupe the binary paths since several commands can be aliases of the same one
	let paths: BTreeSet<&String> = names.iter().filter_map(|name| asset.binaries.get(name.to_str()?)).collect();
	Ok(paths.into_iter().map(PathBuf::from).collect())
}

fn _expose_binaries(patterns: &[(&ToolRequest, &str)], binaries: &mut Vec<PathBuf>) -> Result<(), ShimError> {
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

fn _expose_pypi_binaries(lock: &PypiLock, install_dir: &Path, packages: &[(&ToolRequest, &str)], binaries: &mut Vec<PathBuf>) -> Result<(), ShimError> {
	let names: Vec<&str> = packages.iter().map(|(_, package)| *package).collect();
	let tool_binaries = pypi::tool_binaries(lock, install_dir, &names)?;
	binaries.retain(|binary| tool_binaries.iter().any(|(_, tool_binary)| tool_binary == binary));
	for (request, package) in packages {
		if !tool_binaries.iter().any(|(name, _)| name == package) {
			eprintln!(
				"warning: no binary comes from '{package}' in {}\n  from {}",
				request.tool.identity(),
				request.config_path.display()
			);
		}
	}
	Ok(())
}

pub(crate) fn index_shims(state: &mut State, pinned_installs: &PinnedInstalls<'_>) -> Result<(), ShimError> {
	let index = _index_shims(state, pinned_installs)?;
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
fn _index_shims(state: &State, pinned_installs: &PinnedInstalls<'_>) -> Result<ShimIndex, ShimError> {
	let mut shims: BTreeMap<String, Vec<ShimEntry>> = BTreeMap::new();
	let mut conflicts: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
	for (install_path, pinned) in pinned_installs {
		let install_path = install_path.as_path();
		let Some(IndexedBinaries { binaries, .. }) = state.binaries.get(install_path) else {
			continue;
		};
		let rules = _compile_rename_shims(pinned)?;
		// a version pinned by several lock files gets its shims once, not once per lock
		let mut identities = HashSet::new();
		let mut locked_tools = Vec::new();
		for &(_, locked) in &pinned.locks {
			if identities.insert((locked.identity(), locked.version())) {
				locked_tools.push(locked);
			}
		}
		let mut names: BTreeMap<String, Vec<&PathBuf>> = BTreeMap::new();
		for binary in binaries {
			// windows strips the executable extension and folds case
			let name = if cfg!(windows) {
				binary.file_stem().and_then(OsStr::to_str).map(str::to_ascii_lowercase)
			} else {
				binary.file_name().and_then(OsStr::to_str).map(str::to_owned)
			};
			let Some(name) = name else {
				continue;
			};
			let name = _apply_rename_shims(name, binary, rules.as_ref())?;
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

fn _compile_rename_shims<'a>(pinned: &PinnedInstall<'a>) -> Result<Option<(GlobSet, Vec<String>)>, ShimError> {
	// requests sharing an install path contribute one set of rename rules
	let mut pairs: BTreeSet<(String, &'a str)> = BTreeSet::new();
	for request in &pinned.requests {
		let rename_shims = match &request.tool {
			RequestedTool::Github(req) => req.rename_shims.as_ref(),
			RequestedTool::Aqua(_)
			| RequestedTool::Java(_)
			| RequestedTool::Node(_)
			| RequestedTool::Npm(_)
			| RequestedTool::Python(_)
			| RequestedTool::Pypi(_)
			| RequestedTool::Rust(_) => None,
		};
		let Some(rename_shims) = rename_shims else {
			continue;
		};
		for (source, target) in rename_shims {
			pairs.insert((source.clone(), target.as_str()));
		}
	}
	// aqua command names can differ from the file names, so the lock renames them
	for (_, locked) in &pinned.locks {
		let LockedTool::Aqua(lock) = locked else {
			continue;
		};
		// aliases share a file, so the alphabetically first command names its shim
		let mut commands = BTreeMap::new();
		for (name, path) in lock.assets.iter().flat_map(|asset| &asset.binaries) {
			commands.entry(path).or_insert(name.as_str());
		}
		pairs.extend(commands.into_iter().map(|(path, name)| (globset::escape(path), name)));
	}
	if pairs.is_empty() {
		return Ok(None);
	}
	let mut builder = GlobSetBuilder::new();
	let mut targets = Vec::with_capacity(pairs.len());
	for (source, target) in pairs {
		builder.add(GlobBuilder::new(&source).literal_separator(true).build().map_err(ShimError::Rename)?);
		// windows shim names are lowercase
		targets.push(if cfg!(windows) { target.to_ascii_lowercase() } else { target.to_owned() });
	}
	Ok(Some((builder.build().map_err(ShimError::Rename)?, targets)))
}

fn _apply_rename_shims(name: String, binary: &Path, rules: Option<&(GlobSet, Vec<String>)>) -> Result<String, ShimError> {
	let Some((globset, targets)) = rules else {
		return Ok(name);
	};
	// several rules can match one binary, so keep the distinct targets
	let mut matched = BTreeSet::new();
	for index in globset.matches(binary) {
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
