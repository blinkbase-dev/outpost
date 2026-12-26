use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write;
use std::ops::Not;
use std::path::{Component, Path, PathBuf};

use percent_encoding::percent_decode_str;
use reqwest::Url;
use serde::{Deserialize, Serialize};

use crate::backend::_asset_selection::Target;
use crate::backend::_backend::ArchiveFormat;
use crate::backend::github::GithubOptions;
use crate::backend::java::{JavaError, TemurinOptions};
use crate::backend::node::{NodeError, NodeOptions};
use crate::backend::python::{self, PythonError, PythonOptions, PythonX86_64Level};
use crate::backend::{aqua, github, java, node, npm, pypi, rust};
use crate::config::loader::ConfigFile;
use crate::config::toml::{string_or_list, to_toml_string};
use crate::tools::archive::ResolvedAsset;
use crate::tools::tool_spec::{AquaIdentity, GithubIdentity, Identity, JavaIdentity, NodeIdentity, NpmIdentity, PypiIdentity, PythonIdentity, RustIdentity};

pub(crate) fn read_unverified(path: &Path) -> Result<Lock, LockError> {
	match std::fs::read_to_string(path) {
		Ok(text) if text.trim().is_empty() => Ok(Lock::default()),
		Ok(text) => {
			let mut lock: Lock = toml::from_str(&text)?;
			if lock.version != 1 {
				return Err(LockError::UnsupportedVersion(lock.version));
			}
			for tool in &mut lock.tools {
				match tool {
					LockedTool::Github(lock) => lock.identity.full_name.make_ascii_lowercase(),
					LockedTool::Aqua(_)
					| LockedTool::Java(_)
					| LockedTool::Node(_)
					| LockedTool::Npm(_)
					| LockedTool::Python(_)
					| LockedTool::Pypi(_)
					| LockedTool::Rust(_) => {}
				}
			}
			Ok(lock)
		}
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Lock::default()),
		Err(error) => Err(error.into()),
	}
}

pub(crate) fn write(path: &Path, lock: &Lock) -> Result<(), LockError> {
	let mut tools: Vec<&LockedTool> = lock.tools.iter().collect();
	tools.sort();
	let text = to_toml_string(&LockRef { version: lock.version, tools })?;
	let temp = path.with_extension("lock.tmp");
	let mut file = std::fs::File::create(&temp)?;
	file.write_all(text.as_bytes())?;
	file.sync_all()?;
	drop(file);
	std::fs::rename(&temp, path)?;
	Ok(())
}

pub(crate) fn acquire(data_dir: &Path) -> Result<File, LockError> {
	let file = OpenOptions::new()
		.read(true)
		.write(true)
		.create(true)
		.truncate(false)
		.open(data_dir.join("outpost.lock.guard"))?;
	match file.try_lock() {
		Ok(()) => Ok(file),
		Err(TryLockError::WouldBlock) => Err(LockError::Busy),
		Err(TryLockError::Error(error)) => Err(error.into()),
	}
}

#[derive(Default)]
pub(crate) struct Locks {
	lock_by_path: BTreeMap<PathBuf, Lock>, // keyed by the lock file path
	tool_index_by_identity: HashMap<PathBuf, HashMap<Identity, usize>>,
	changes: BTreeMap<PathBuf, Vec<LockChange>>,
}

impl Locks {
	pub(crate) fn read(files: &[ConfigFile]) -> Result<Self, LockError> {
		let mut lock_by_path = BTreeMap::new();
		for file in files {
			if !lock_by_path.contains_key(&file.lock_path) {
				lock_by_path.insert(file.lock_path.clone(), read_unverified(&file.lock_path)?);
			}
		}
		let locks = Self::new(lock_by_path);
		locks.check()?;
		Ok(locks)
	}

	pub(crate) fn new(lock_by_path: BTreeMap<PathBuf, Lock>) -> Self {
		let mut tool_index_by_identity: HashMap<PathBuf, HashMap<Identity, usize>> = HashMap::new();
		for (path, lock) in &lock_by_path {
			let indexes = tool_index_by_identity.entry(path.clone()).or_default();
			for (index, tool) in lock.tools.iter().enumerate() {
				indexes.insert(tool.identity(), index);
			}
		}
		Self {
			lock_by_path,
			tool_index_by_identity,
			changes: BTreeMap::new(),
		}
	}

	pub(crate) fn tool(&self, path: &PathBuf, identity: &Identity) -> Option<&LockedTool> {
		let index = self.tool_index_by_identity.get(path)?.get(identity)?;
		Some(&self.lock_by_path[path].tools[*index])
	}

	// an entry replaces the entry of the same tool and marks the lock only when it differs
	pub(crate) fn upsert(&mut self, path: &PathBuf, entry: LockedTool) {
		let (Some(lock), Some(indexes)) = (self.lock_by_path.get_mut(path), self.tool_index_by_identity.get_mut(path)) else {
			unreachable!("every request's lock is read before install");
		};
		let identity = entry.identity();
		let change = match indexes.get(&identity).copied() {
			Some(index) if lock.tools[index] == entry => return,
			Some(index) => {
				let old_tool = std::mem::replace(&mut lock.tools[index], entry.clone());
				LockChange::Replaced {
					old_tool: Box::new(old_tool),
					new_tool: Box::new(entry),
				}
			}
			None => {
				indexes.insert(identity, lock.tools.len());
				lock.tools.push(entry.clone());
				LockChange::Added(entry)
			}
		};
		self.changes.entry(path.clone()).or_default().push(change);
	}

	pub(crate) fn retain(&mut self, keep: impl Fn(&PathBuf, &LockedTool) -> bool) {
		for (path, lock) in &mut self.lock_by_path {
			let removed: Vec<_> = lock.tools.extract_if(.., |tool| !keep(path, tool)).map(LockChange::Removed).collect();
			if removed.is_empty() {
				continue;
			}
			self.changes.entry(path.clone()).or_default().extend(removed);
			// reindex because dropped entries shift the positions after them
			let indexes = self.tool_index_by_identity.entry(path.clone()).or_default();
			indexes.clear();
			for (index, tool) in lock.tools.iter().enumerate() {
				indexes.insert(tool.identity(), index);
			}
		}
	}

	pub(crate) fn changes(&self, writable: &[&PathBuf]) -> Vec<(&PathBuf, Vec<&LockChange>)> {
		let mut changes_by_path = Vec::new();
		for (path, changes) in self.changes.iter().filter(|(path, _)| writable.contains(path)) {
			let mut changes: Vec<&LockChange> = changes.iter().collect();
			// keep the old and new entry of one tool next to each other
			changes.sort_by_key(|change| change.tool().identity().family_key());
			changes_by_path.push((path, changes));
		}
		changes_by_path
	}

	// only changed locks are written so a config without tools never gets an empty lock
	pub(crate) fn write(&self, writable: &[&PathBuf]) -> Result<(), LockError> {
		for path in self.changes.keys().filter(|path| writable.contains(path)) {
			write(path, &self.lock_by_path[path])?;
		}
		Ok(())
	}

	pub(crate) fn check(&self) -> Result<(), LockError> {
		for lock in self.lock_by_path.values() {
			_check_tools(&lock.tools)?;
		}
		// the lock is shared across hosts, so every target is checked
		for target in LockTarget::ALL {
			let mut tool_by_install_path: HashMap<PathBuf, (&PathBuf, &LockedTool)> = HashMap::new();
			for (lock_path, lock) in &self.lock_by_path {
				for tool in &lock.tools {
					// rust toolchains share one folder by design so they never collide
					if matches!(tool, LockedTool::Rust(_)) {
						continue;
					}
					// a hand-edited lock can hold backslashes, and they nest the path on windows
					let install_path = tool.install_path(target);
					if !_valid_install_path(&install_path) {
						return Err(LockError::InvalidInstallPath(install_path));
					}
					// a tool sharing an install path must be the same tool at the same version
					match tool_by_install_path.get(&install_path) {
						// 'owner/repo.js' and 'owner/repo-js' sanitize to github_owner_repo_js
						Some((current_lock_path, current)) if !current.identity().install_prefix_matches(&tool.identity()) => {
							return Err(LockError::ConflictingInstallPath {
								path: install_path,
								current: current.identity().to_string(),
								current_lock_path: current_lock_path.as_path().into(),
								incoming: tool.identity().to_string(),
								incoming_lock_path: lock_path.as_path().into(),
							});
						}
						// tags 'v1.0.0' and '1.0.0' normalize to github_owner_repo/1.0.0
						Some((current_lock_path, current)) if current.version() != tool.version() => {
							return Err(LockError::ConflictingVersion {
								path: install_path,
								current: current.version().to_owned(),
								current_lock_path: current_lock_path.as_path().into(),
								incoming: tool.version().to_owned(),
								incoming_lock_path: lock_path.as_path().into(),
							});
						}
						Some(_) => {}
						None => {
							tool_by_install_path.insert(install_path, (lock_path, tool));
						}
					}
				}
			}
		}
		Ok(())
	}

	// locks of registered configs are skipped because their projects may download from other mirrors
	pub(crate) fn check_urls(&self, writable: &[&PathBuf]) -> Result<(), LockError> {
		let normalize = |url: &Url| percent_decode_str(url.path()).decode_utf8_lossy().to_ascii_lowercase();
		for (path, lock) in self.lock_by_path.iter().filter(|(path, _)| writable.contains(path)) {
			for tool in &lock.tools {
				let Some(prefix) = tool.asset_url_prefix()? else {
					continue;
				};
				let prefix_path = normalize(&prefix);
				for url in tool.asset_urls() {
					let valid = Url::parse(url).is_ok_and(|url| {
						let url_path = normalize(&url);
						let file = url_path.strip_prefix(&prefix_path).unwrap_or_default();
						url.origin() == prefix.origin() && !file.is_empty() && !file.contains(['/', '\\'])
					});
					if !valid {
						return Err(LockError::UnexpectedAssetUrl {
							url: url.to_owned(),
							identity: Box::new(tool.identity()),
							expected: prefix.to_string(),
							lock_path: path.clone(),
						});
					}
				}
			}
		}
		Ok(())
	}

	pub(crate) fn iter(&self) -> impl Iterator<Item = (&PathBuf, &Lock)> {
		self.lock_by_path.iter()
	}
}

pub(crate) enum LockChange {
	Added(LockedTool),
	Removed(LockedTool),
	Replaced { old_tool: Box<LockedTool>, new_tool: Box<LockedTool> },
}

impl LockChange {
	fn tool(&self) -> &LockedTool {
		match self {
			Self::Added(tool) | Self::Removed(tool) => tool,
			Self::Replaced { new_tool, .. } => new_tool,
		}
	}
}

impl fmt::Display for LockChange {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Added(tool) => write!(f, "+ {} ({})", tool.identity(), tool.version()),
			Self::Removed(tool) => write!(f, "- {} ({})", tool.identity(), tool.version()),
			// the version stays the same when only the packages or files changed
			Self::Replaced { old_tool, new_tool } if old_tool.version() == new_tool.version() => {
				write!(f, "~ {} ({})", new_tool.identity(), new_tool.version())
			}
			Self::Replaced { old_tool, new_tool } => {
				write!(f, "~ {} ({} -> {})", new_tool.identity(), old_tool.version(), new_tool.version())
			}
		}
	}
}

fn _check_tools(tools: &[LockedTool]) -> Result<(), LockError> {
	let mut identities = HashSet::new();
	for tool in tools {
		let identity = tool.identity();
		if !identities.insert(identity.clone()) {
			return Err(LockError::DuplicateIdentity(Box::new(identity)));
		}
		// the integrity and targets of every asset, borrowed from the backend's own assets
		let assets: Vec<(&str, &[LockTarget])> = match tool {
			LockedTool::Aqua(lock) => lock.assets.iter().map(|asset| (asset.integrity.as_str(), asset.targets.as_slice())).collect(),
			LockedTool::Github(lock) => lock.assets.iter().map(|asset| (asset.integrity.as_str(), asset.targets.as_slice())).collect(),
			LockedTool::Java(lock) => lock.assets.iter().map(|asset| (asset.integrity.as_str(), asset.targets.as_slice())).collect(),
			LockedTool::Node(lock) => lock.assets.iter().map(|asset| (asset.integrity.as_str(), asset.targets.as_slice())).collect(),
			LockedTool::Python(lock) => lock.assets.iter().map(|asset| (asset.integrity.as_str(), asset.targets.as_slice())).collect(),
			LockedTool::Npm(_) | LockedTool::Pypi(_) | LockedTool::Rust(_) => Vec::new(),
		};
		for &(integrity, targets) in &assets {
			if targets.is_empty() {
				return Err(LockError::MissingTargets(Box::new(identity)));
			}
			let is_valid_checksum = integrity.split_once(':').is_some_and(|(algorithm, hex)| {
				INTEGRITY_ALGORITHMS
					.iter()
					.any(|(name, length)| *name == algorithm && hex.len() == *length && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
			});
			// only aqua and github assets can be published without a checksum
			let is_unverified = integrity.is_empty() && matches!(tool, LockedTool::Aqua(_) | LockedTool::Github(_));
			if !is_valid_checksum && !is_unverified {
				return Err(LockError::InvalidIntegrity {
					identity: Box::new(identity),
					integrity: integrity.to_owned(),
				});
			}
		}
		// each target installs from exactly one asset, and python from one of each level
		let duplicate = match tool {
			LockedTool::Python(lock) => {
				let mut seen = HashSet::new();
				lock
					.assets
					.iter()
					.flat_map(|asset| asset.targets.iter().map(move |target| (*target, asset.x86_64_level)))
					.find(|key| !seen.insert(*key))
					.map(|(target, _)| target)
			}
			LockedTool::Aqua(_)
			| LockedTool::Github(_)
			| LockedTool::Java(_)
			| LockedTool::Node(_)
			| LockedTool::Npm(_)
			| LockedTool::Pypi(_)
			| LockedTool::Rust(_) => {
				let mut seen = HashSet::new();
				assets
					.iter()
					.flat_map(|(_, targets)| targets.iter().copied())
					.find(|target| !seen.insert(*target))
			}
		};
		if let Some(target) = duplicate {
			return Err(LockError::DuplicateTarget {
				identity: Box::new(identity),
				target,
			});
		}
		if let LockedTool::Npm(lock) = tool
			&& lock.lockfile_version != 3
		{
			return Err(LockError::UnsupportedLockfileVersion {
				identity: Box::new(identity),
				version: lock.lockfile_version,
			});
		}
		let files: Vec<(String, String)> = match tool {
			LockedTool::Aqua(lock) => lock.assets.iter().flat_map(|asset| asset.files.clone()).collect(),
			LockedTool::Github(lock) => {
				let assets = lock.assets.iter();
				let files = assets.filter_map(|asset| github::files(&lock.identity.full_name, &asset.format, asset.targets[0]));
				files.flatten().collect()
			}
			LockedTool::Java(_) | LockedTool::Node(_) | LockedTool::Npm(_) | LockedTool::Python(_) | LockedTool::Pypi(_) | LockedTool::Rust(_) => Vec::new(),
		};
		if let Some((command, path)) = files.into_iter().find(|(command, path)| !_valid_command(command) || !_valid_file_path(path)) {
			return Err(LockError::InvalidFileEntry {
				identity: Box::new(identity),
				command,
				path,
			});
		}
	}
	Ok(())
}

fn _valid_install_path(path: &Path) -> bool {
	let mut components = path.components();
	matches!(components.next(), Some(Component::Normal(_))) && matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

// a command names its shim and link, so it cannot contain folders
fn _valid_command(command: &str) -> bool {
	_valid_file_path(command) && !command.contains('/')
}

// the lock is shared across hosts, so windows separators and drives are rejected on every host
fn _valid_file_path(path: &str) -> bool {
	!path.is_empty() && !path.contains(['\\', ':']) && Path::new(path).components().all(|component| matches!(component, Component::Normal(_)))
}

#[derive(Deserialize)]
pub(crate) struct Lock {
	pub(crate) version: u32,
	#[serde(default, rename = "tool")]
	pub(crate) tools: Vec<LockedTool>,
}

#[derive(Serialize)]
struct LockRef<'a> {
	version: u32,
	#[serde(rename = "tool")]
	tools: Vec<&'a LockedTool>,
}

impl Default for Lock {
	fn default() -> Self {
		Self { version: 1, tools: Vec::new() }
	}
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(tag = "backend", rename_all = "lowercase")]
pub(crate) enum LockedTool {
	Aqua(AquaLock),
	Github(GithubLock),
	Java(JavaLock),
	Node(NodeLock),
	Npm(NpmLock),
	Python(PythonLock),
	Pypi(PypiLock),
	Rust(RustLock),
}

impl LockedTool {
	pub(crate) fn identity(&self) -> Identity {
		match self {
			Self::Aqua(lock) => Identity::Aqua(lock.identity.clone()),
			Self::Github(lock) => Identity::Github(lock.identity.clone()),
			Self::Java(lock) => Identity::Java(lock.identity.clone()),
			Self::Node(lock) => Identity::Node(lock.identity.clone()),
			Self::Npm(lock) => Identity::Npm(lock.identity.clone()),
			Self::Python(lock) => Identity::Python(lock.identity.clone()),
			Self::Pypi(lock) => Identity::Pypi(lock.identity.clone()),
			Self::Rust(lock) => Identity::Rust(lock.identity.clone()),
		}
	}

	pub(crate) fn version(&self) -> &str {
		match self {
			Self::Aqua(lock) => &lock.version,
			Self::Github(lock) => &lock.tag_name,
			Self::Java(lock) => &lock.version,
			Self::Node(lock) => &lock.version,
			Self::Npm(lock) => &lock.version,
			Self::Python(lock) => &lock.version,
			Self::Pypi(lock) => &lock.version,
			Self::Rust(lock) => &lock.version,
		}
	}

	pub(crate) fn install_path(&self, target: LockTarget) -> PathBuf {
		match self {
			Self::Aqua(lock) => aqua::install_path(lock),
			Self::Github(lock) => github::install_path(lock.identity.api_url.as_ref(), &lock.identity.full_name, &lock.tag_name),
			Self::Java(lock) => java::install_path(lock.identity.distribution, &lock.version),
			Self::Node(lock) => node::install_path(&lock.version),
			Self::Npm(lock) => npm::install_path(lock),
			Self::Python(lock) => python::install_path(target, lock),
			Self::Pypi(lock) => pypi::install_path(lock),
			Self::Rust(_) => rust::install_path(),
		}
	}

	pub(crate) fn installer(&self) -> Installer {
		match self {
			Self::Aqua(_) | Self::Github(_) | Self::Java(_) | Self::Node(_) | Self::Python(_) => Installer::Archive,
			Self::Npm(_) => Installer::Npm,
			Self::Pypi(_) => Installer::Uv,
			Self::Rust(_) => Installer::Rustup,
		}
	}

	// a release without an asset for this target fails rather than resolves again
	pub(crate) fn asset_for(&self, target: LockTarget) -> Result<ResolvedAsset, LockError> {
		let asset = match self {
			Self::Aqua(lock) => lock.assets.iter().find(|asset| asset.targets.contains(&target)).map(|asset| ResolvedAsset {
				url: asset.url.clone(),
				size: asset.size,
				format: asset.format.clone(),
				integrity: asset.integrity.clone(),
				strip_wrappers: false,
				files: Some(asset.files.clone()),
			}),
			Self::Github(lock) => lock.assets.iter().find(|asset| asset.targets.contains(&target)).map(|asset| ResolvedAsset {
				url: asset.url.clone(),
				size: Some(asset.size),
				format: asset.format.clone(),
				integrity: asset.integrity.clone(),
				strip_wrappers: true,
				files: github::files(&lock.identity.full_name, &asset.format, target),
			}),
			Self::Java(lock) => lock.assets.iter().find(|asset| asset.targets.contains(&target)).map(|asset| ResolvedAsset {
				url: asset.url.clone(),
				size: Some(asset.size),
				format: asset.format.clone(),
				integrity: asset.integrity.clone(),
				strip_wrappers: true,
				files: None,
			}),
			Self::Node(lock) => lock.assets.iter().find(|asset| asset.targets.contains(&target)).map(|asset| ResolvedAsset {
				url: asset.url.clone(),
				size: Some(asset.size),
				format: asset.format.clone(),
				integrity: asset.integrity.clone(),
				strip_wrappers: true,
				files: None,
			}),
			Self::Python(lock) => python::asset_for(target, lock)?.map(|asset| ResolvedAsset {
				url: asset.url,
				size: Some(asset.size),
				format: asset.format,
				integrity: asset.integrity,
				strip_wrappers: true,
				files: None,
			}),
			// npm, uv and rustup download their own files so there is nothing to fetch
			Self::Npm(_) | Self::Pypi(_) | Self::Rust(_) => None,
		};
		asset.ok_or_else(|| LockError::NoAsset {
			target,
			version: self.version().to_owned(),
		})
	}

	fn asset_urls(&self) -> Vec<&str> {
		match self {
			Self::Aqua(lock) => lock.assets.iter().map(|asset| asset.url.as_str()).collect(),
			Self::Github(lock) => lock.assets.iter().map(|asset| asset.url.as_str()).collect(),
			Self::Java(lock) => lock.assets.iter().map(|asset| asset.url.as_str()).collect(),
			Self::Node(lock) => lock.assets.iter().map(|asset| asset.url.as_str()).collect(),
			Self::Python(lock) => lock.assets.iter().map(|asset| asset.url.as_str()).collect(),
			Self::Npm(_) | Self::Pypi(_) | Self::Rust(_) => Vec::new(),
		}
	}

	fn asset_url_prefix(&self) -> Result<Option<Url>, LockError> {
		let prefix = match self {
			Self::Github(lock) => GithubOptions::default()
				.with_api_url(lock.identity.api_url.as_ref())
				.asset_url_prefix(&lock.identity.full_name, &lock.tag_name),
			Self::Java(lock) => match lock.identity.distribution {
				java::JavaDistribution::Temurin => TemurinOptions::from_process()?.asset_url_prefix(&lock.version),
			},
			Self::Node(lock) => NodeOptions::from_process()?.asset_url_prefix(&lock.version),
			Self::Python(lock) => PythonOptions::from_process()?.asset_url_prefix(&lock.version, &lock.build),
			// an aqua package can be on any host so its urls have no common prefix
			Self::Aqua(_) | Self::Npm(_) | Self::Pypi(_) | Self::Rust(_) => return Ok(None),
		};
		Ok(Some(prefix))
	}

	pub(crate) fn backend_env(&self, install_dir: &Path) -> BTreeMap<String, String> {
		match self {
			Self::Aqua(_) | Self::Github(_) | Self::Java(_) | Self::Node(_) | Self::Npm(_) | Self::Python(_) | Self::Pypi(_) => BTreeMap::new(),
			Self::Rust(lock) => rust::env(install_dir, &lock.version),
		}
	}
}

impl fmt::Display for LockedTool {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Aqua(lock) => write!(f, "aqua:{}@{}", lock.identity.name, lock.version),
			Self::Github(lock) => {
				write!(f, "github:{}@{}", lock.identity.full_name, lock.tag_name)?;
				if let Some(url) = &lock.identity.api_url {
					write!(f, " ({url})")?;
				}
				Ok(())
			}
			Self::Java(lock) => write!(f, "core:java@{}-{}", lock.identity.distribution, lock.version),
			Self::Node(lock) => write!(f, "core:node@{}", lock.version),
			Self::Npm(lock) => {
				write!(f, "npm:{}@{}", lock.identity.name, lock.version)?;
				if let Some(url) = lock.identity.git.as_ref().or(lock.identity.registry.as_ref()) {
					write!(f, " ({url})")?;
				}
				Ok(())
			}
			Self::Python(lock) => f.write_str(&python::display_name(lock.identity.variant, Some(&lock.version), lock.identity.x86_64_level)),
			Self::Pypi(lock) => {
				write!(f, "pypi:{}@{}", lock.identity.name, lock.version)?;
				if let Some(url) = lock.identity.git.as_ref().or(lock.identity.index.as_ref()) {
					write!(f, " ({url})")?;
				}
				Ok(())
			}
			Self::Rust(lock) => write!(f, "core:rust@{}", lock.version),
		}
	}
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) enum Installer {
	Archive,
	Npm,
	Uv,
	Rustup,
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct AquaLock {
	#[serde(flatten)]
	pub(crate) identity: AquaIdentity,
	pub(crate) version: String,
	#[serde(default, rename = "asset", skip_serializing_if = "Vec::is_empty")]
	pub(crate) assets: Vec<AquaAsset>,
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct GithubLock {
	#[serde(flatten)]
	pub(crate) identity: GithubIdentity,
	pub(crate) tag_name: String,
	#[serde(default, rename = "asset", skip_serializing_if = "Vec::is_empty")]
	pub(crate) assets: Vec<GithubAsset>,
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct JavaLock {
	#[serde(flatten)]
	pub(crate) identity: JavaIdentity,
	pub(crate) version: String,
	#[serde(default, rename = "asset", skip_serializing_if = "Vec::is_empty")]
	pub(crate) assets: Vec<JavaAsset>,
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct NodeLock {
	#[serde(flatten)]
	pub(crate) identity: NodeIdentity,
	pub(crate) version: String,
	#[serde(default, rename = "asset", skip_serializing_if = "Vec::is_empty")]
	pub(crate) assets: Vec<NodeAsset>,
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct NpmLock {
	#[serde(flatten)]
	pub(crate) identity: NpmIdentity,
	pub(crate) version: String,
	pub(crate) lockfile_version: u32,
	pub(crate) npm_packages: BTreeMap<String, NpmPackage>, // keyed by path as in package-lock.json
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct PythonLock {
	#[serde(flatten)]
	pub(crate) identity: PythonIdentity,
	pub(crate) version: String,
	pub(crate) build: String,
	#[serde(default, rename = "asset", skip_serializing_if = "Vec::is_empty")]
	pub(crate) assets: Vec<PythonAsset>,
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct PypiLock {
	#[serde(flatten)]
	pub(crate) identity: PypiIdentity,
	pub(crate) version: String,
	pub(crate) python_version: String, // the packages are resolved for this version and can differ for others
	pub(crate) pypi_packages: BTreeMap<String, Vec<String>>, // hashes keyed by requirement as in requirements.txt
}

// rustup downloads and verifies the toolchain so the lock holds no assets
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct RustLock {
	#[serde(flatten)]
	pub(crate) identity: RustIdentity,
	pub(crate) version: String,
}

// supported integrity algorithms and their hex digest lengths
const INTEGRITY_ALGORITHMS: [(&str, usize); 2] = [("sha256", 64), ("sha512", 128)];

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct AquaAsset {
	pub(crate) targets: Vec<LockTarget>,
	pub(crate) url: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub(crate) size: Option<u64>, // some servers do not report one
	pub(crate) format: ArchiveFormat,
	pub(crate) integrity: String,
	pub(crate) files: BTreeMap<String, String>, // paths inside the install folder keyed by command name
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct GithubAsset {
	pub(crate) targets: Vec<LockTarget>, // one file can serve several targets, as universal macos builds do
	pub(crate) url: String,
	pub(crate) size: u64,
	pub(crate) format: ArchiveFormat,
	pub(crate) integrity: String,
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct JavaAsset {
	pub(crate) targets: Vec<LockTarget>,
	pub(crate) url: String,
	pub(crate) size: u64,
	pub(crate) format: ArchiveFormat,
	pub(crate) integrity: String,
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct NodeAsset {
	pub(crate) targets: Vec<LockTarget>,
	pub(crate) url: String,
	pub(crate) size: u64,
	pub(crate) format: ArchiveFormat,
	pub(crate) integrity: String,
}

// the package-lock.json fields that npm needs to install the same packages again
#[derive(Clone, Debug, Default, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct NpmPackage {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub(crate) name: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub(crate) version: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub(crate) resolved: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub(crate) integrity: Option<String>,
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub(crate) bundle_dependencies: Vec<String>,
	#[serde(skip_serializing_if = "Vec::is_empty", deserialize_with = "string_or_list")]
	pub(crate) cpu: Vec<String>,
	#[serde(skip_serializing_if = "Not::not")]
	pub(crate) has_install_script: bool,
	#[serde(skip_serializing_if = "Not::not")]
	pub(crate) has_shrinkwrap: bool,
	#[serde(skip_serializing_if = "Not::not")]
	pub(crate) in_bundle: bool,
	#[serde(skip_serializing_if = "Vec::is_empty", deserialize_with = "string_or_list")]
	pub(crate) libc: Vec<String>,
	#[serde(skip_serializing_if = "Not::not")]
	pub(crate) optional: bool,
	#[serde(skip_serializing_if = "Vec::is_empty", deserialize_with = "string_or_list")]
	pub(crate) os: Vec<String>,
	#[serde(skip_serializing_if = "Not::not")]
	pub(crate) peer: bool,
	#[serde(skip_serializing_if = "BTreeMap::is_empty")]
	pub(crate) dependencies: BTreeMap<String, String>,
	#[serde(skip_serializing_if = "BTreeMap::is_empty")]
	pub(crate) accept_dependencies: BTreeMap<String, String>,
	#[serde(skip_serializing_if = "BTreeMap::is_empty")]
	pub(crate) bin: BTreeMap<String, String>,
	#[serde(skip_serializing_if = "BTreeMap::is_empty")]
	pub(crate) optional_dependencies: BTreeMap<String, String>,
	#[serde(skip_serializing_if = "BTreeMap::is_empty")]
	pub(crate) peer_dependencies: BTreeMap<String, String>,
	#[serde(skip_serializing_if = "BTreeMap::is_empty")]
	pub(crate) peer_dependencies_meta: BTreeMap<String, NpmPeerMeta>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(default)]
pub(crate) struct NpmPeerMeta {
	pub(crate) optional: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct PythonAsset {
	pub(crate) targets: Vec<LockTarget>,
	pub(crate) x86_64_level: PythonX86_64Level,
	pub(crate) url: String,
	pub(crate) size: u64,
	pub(crate) format: ArchiveFormat,
	pub(crate) integrity: String,
}

pub(crate) fn select_assets<T>(
	targets: &[LockTarget],
	mut select: impl FnMut(LockTarget) -> Option<T>,
	fields: impl Fn(&mut T) -> (&str, &mut Vec<LockTarget>),
) -> Vec<T> {
	let mut assets: Vec<T> = Vec::new();
	let mut index_by_url: HashMap<String, usize> = HashMap::new();
	for &target in targets {
		// select an asset for every given target, skipping a target without one
		let Some(mut asset) = select(target) else {
			continue;
		};
		let (url, _) = fields(&mut asset);
		// lock an asset shared by several targets once, reusing the one an earlier target picked
		match index_by_url.get(url) {
			Some(&index) => {
				let (_, targets) = fields(&mut assets[index]);
				targets.push(target);
			}
			None => {
				index_by_url.insert(url.to_owned(), assets.len());
				assets.push(asset);
			}
		}
	}
	assets
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) enum LockTarget {
	#[serde(rename = "x86_64-linux-gnu")]
	X86_64LinuxGnu,
	#[serde(rename = "aarch64-linux-gnu")]
	Aarch64LinuxGnu,
	#[serde(rename = "x86_64-linux-musl")]
	X86_64LinuxMusl,
	#[serde(rename = "aarch64-linux-musl")]
	Aarch64LinuxMusl,
	#[serde(rename = "x86_64-macos")]
	X86_64Macos,
	#[serde(rename = "aarch64-macos")]
	Aarch64Macos,
	#[serde(rename = "x86_64-windows-msvc")]
	X86_64WindowsMsvc,
	#[serde(rename = "aarch64-windows-msvc")]
	Aarch64WindowsMsvc,
}

impl LockTarget {
	pub(crate) const ALL: [Self; 8] = [
		Self::X86_64LinuxGnu,
		Self::Aarch64LinuxGnu,
		Self::X86_64LinuxMusl,
		Self::Aarch64LinuxMusl,
		Self::X86_64Macos,
		Self::Aarch64Macos,
		Self::X86_64WindowsMsvc,
		Self::Aarch64WindowsMsvc,
	];

	pub(crate) fn current() -> Result<Self, LockError> {
		let target = Target::current();
		Self::from_target(&target).ok_or_else(|| LockError::UnsupportedPlatform {
			os: target.os.to_owned(),
			arch: target.arch.to_owned(),
			libc: target.libc.to_owned(),
		})
	}

	// other platforms fail rather than install a tool without a locked asset
	pub(crate) fn from_target(target: &Target) -> Option<Self> {
		match (target.arch, target.os, target.libc) {
			("x86_64", "linux", "gnu") => Some(Self::X86_64LinuxGnu),
			("aarch64", "linux", "gnu") => Some(Self::Aarch64LinuxGnu),
			("x86_64", "linux", "musl") => Some(Self::X86_64LinuxMusl),
			("aarch64", "linux", "musl") => Some(Self::Aarch64LinuxMusl),
			("x86_64", "macos", _) => Some(Self::X86_64Macos),
			("aarch64", "macos", _) => Some(Self::Aarch64Macos),
			("x86_64", "windows", "msvc") => Some(Self::X86_64WindowsMsvc),
			("aarch64", "windows", "msvc") => Some(Self::Aarch64WindowsMsvc),
			_ => None,
		}
	}

	pub(crate) fn target(self) -> Target {
		let (arch, os, libc) = match self {
			Self::X86_64LinuxGnu => ("x86_64", "linux", "gnu"),
			Self::Aarch64LinuxGnu => ("aarch64", "linux", "gnu"),
			Self::X86_64LinuxMusl => ("x86_64", "linux", "musl"),
			Self::Aarch64LinuxMusl => ("aarch64", "linux", "musl"),
			Self::X86_64Macos => ("x86_64", "macos", ""),
			Self::Aarch64Macos => ("aarch64", "macos", ""),
			Self::X86_64WindowsMsvc => ("x86_64", "windows", "msvc"),
			Self::Aarch64WindowsMsvc => ("aarch64", "windows", "msvc"),
		};
		Target { os, arch, libc }
	}
}

impl fmt::Display for LockTarget {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(match self {
			Self::X86_64LinuxGnu => "x86_64-linux-gnu",
			Self::Aarch64LinuxGnu => "aarch64-linux-gnu",
			Self::X86_64LinuxMusl => "x86_64-linux-musl",
			Self::Aarch64LinuxMusl => "aarch64-linux-musl",
			Self::X86_64Macos => "x86_64-macos",
			Self::Aarch64Macos => "aarch64-macos",
			Self::X86_64WindowsMsvc => "x86_64-windows-msvc",
			Self::Aarch64WindowsMsvc => "aarch64-windows-msvc",
		})
	}
}

#[derive(Debug)]
pub(crate) enum LockError {
	Io(std::io::Error),
	Parse(toml::de::Error),
	UnsupportedVersion(u32),
	Serialize(toml_edit::ser::Error),
	Busy,
	DuplicateIdentity(Box<Identity>),
	MissingTargets(Box<Identity>),
	InvalidIntegrity {
		identity: Box<Identity>,
		integrity: String,
	},
	DuplicateTarget {
		identity: Box<Identity>,
		target: LockTarget,
	},
	UnsupportedLockfileVersion {
		identity: Box<Identity>,
		version: u32,
	},
	InvalidInstallPath(PathBuf),
	InvalidFileEntry {
		identity: Box<Identity>,
		command: String,
		path: String,
	},
	UnexpectedAssetUrl {
		url: String,
		identity: Box<Identity>,
		expected: String,
		lock_path: PathBuf,
	},
	ConflictingInstallPath {
		path: PathBuf,
		current: String,
		current_lock_path: Box<Path>,
		incoming: String,
		incoming_lock_path: Box<Path>,
	},
	ConflictingVersion {
		path: PathBuf,
		current: String,
		current_lock_path: Box<Path>,
		incoming: String,
		incoming_lock_path: Box<Path>,
	},
	Java(JavaError),
	Node(NodeError),
	Python(PythonError),
	NoAsset {
		target: LockTarget,
		version: String,
	},
	UnsupportedPlatform {
		os: String,
		arch: String,
		libc: String,
	},
}

impl From<std::io::Error> for LockError {
	fn from(error: std::io::Error) -> Self {
		Self::Io(error)
	}
}

impl From<toml::de::Error> for LockError {
	fn from(error: toml::de::Error) -> Self {
		Self::Parse(error)
	}
}

impl From<toml_edit::ser::Error> for LockError {
	fn from(error: toml_edit::ser::Error) -> Self {
		Self::Serialize(error)
	}
}

impl From<JavaError> for LockError {
	fn from(error: JavaError) -> Self {
		Self::Java(error)
	}
}

impl From<NodeError> for LockError {
	fn from(error: NodeError) -> Self {
		Self::Node(error)
	}
}

impl From<PythonError> for LockError {
	fn from(error: PythonError) -> Self {
		Self::Python(error)
	}
}

impl fmt::Display for LockError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Io(error) => write!(f, "lock file io failed:\n{error}"),
			Self::Parse(error) => write!(f, "lock file parse failed:\n{error}"),
			Self::UnsupportedVersion(version) => write!(f, "unsupported lock version {version}, expected 1"),
			Self::Serialize(error) => write!(f, "lock file serialize failed:\n{error}"),
			Self::Busy => write!(f, "another outpost install is already running"),
			Self::DuplicateIdentity(identity) => write!(f, "duplicate tool '{identity}' in lock"),
			Self::MissingTargets(identity) => write!(f, "asset of '{identity}' has no targets in lock"),
			Self::InvalidIntegrity { identity, integrity } => {
				let algorithms = INTEGRITY_ALGORITHMS.map(|(name, _)| name).join("|");
				write!(f, "invalid integrity '{integrity}' of '{identity}' in lock, expected {algorithms}:<hex>")
			}
			Self::DuplicateTarget { identity, target } => write!(f, "target {target} of '{identity}' is in more than one asset in lock"),
			Self::UnsupportedLockfileVersion { identity, version } => write!(f, "unsupported npm lockfile version {version} of '{identity}' in lock, expected 3"),
			Self::InvalidInstallPath(path) => write!(f, "invalid install path '{}' in lock", path.display()),
			Self::InvalidFileEntry { identity, command, path } => write!(f, "invalid file '{command}' = '{path}' of '{identity}' in lock"),
			Self::UnexpectedAssetUrl {
				url,
				identity,
				expected,
				lock_path,
			} => {
				write!(f, "unexpected asset url '{url}' of '{identity}', expected '{expected}<file>'")?;
				write!(f, "\n  in {}", lock_path.display())
			}
			Self::ConflictingInstallPath {
				path,
				current,
				current_lock_path,
				incoming,
				incoming_lock_path,
			} => {
				write!(f, "install path '{}' is shared by '{current}' and '{incoming}'", path.display())?;
				write!(f, "\n  in {}", current_lock_path.display())?;
				if incoming_lock_path != current_lock_path {
					write!(f, "\n  in {}", incoming_lock_path.display())?;
				}
				Ok(())
			}
			Self::ConflictingVersion {
				path,
				current,
				current_lock_path,
				incoming,
				incoming_lock_path,
			} => {
				write!(f, "install path '{}' is shared by versions '{incoming}' and '{current}'", path.display())?;
				write!(f, "\n  in {}", current_lock_path.display())?;
				if incoming_lock_path != current_lock_path {
					write!(f, "\n  in {}", incoming_lock_path.display())?;
				}
				Ok(())
			}
			Self::Java(error) => write!(f, "{error}"),
			Self::Node(error) => write!(f, "{error}"),
			Self::Python(error) => write!(f, "{error}"),
			Self::NoAsset { target, version } => write!(f, "no asset locked for {target} in {version}"),
			Self::UnsupportedPlatform { os, arch, libc } if libc.is_empty() => write!(f, "unsupported platform {arch}-{os}"),
			Self::UnsupportedPlatform { os, arch, libc } => write!(f, "unsupported platform {arch}-{os}-{libc}"),
		}
	}
}

impl std::error::Error for LockError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		match self {
			Self::Io(error) => Some(error),
			Self::Parse(error) => Some(error),
			Self::UnsupportedVersion(_) => None,
			Self::Serialize(error) => Some(error),
			Self::Busy => None,
			Self::DuplicateIdentity(_) => None,
			Self::MissingTargets(_) => None,
			Self::InvalidIntegrity { .. } => None,
			Self::DuplicateTarget { .. } => None,
			Self::UnsupportedLockfileVersion { .. } => None,
			Self::InvalidInstallPath(_) => None,
			Self::InvalidFileEntry { .. } => None,
			Self::UnexpectedAssetUrl { .. } => None,
			Self::ConflictingInstallPath { .. } => None,
			Self::ConflictingVersion { .. } => None,
			Self::Java(error) => std::error::Error::source(error),
			Self::Node(error) => std::error::Error::source(error),
			Self::Python(error) => std::error::Error::source(error),
			Self::NoAsset { .. } => None,
			Self::UnsupportedPlatform { .. } => None,
		}
	}
}

#[cfg(test)]
mod locks_tests {
	use indoc::{formatdoc, indoc};

	use super::*;
	use crate::backend::_fixtures::{gh_identity, gh_lock, locks};
	use crate::config::loader::{Config, ConfigScope};
	use crate::tools::tool_request::{self, ToolRequest};

	fn _write_lock(path: &Path, tag_name: &str) {
		std::fs::create_dir_all(path.parent().unwrap()).unwrap();
		let text = formatdoc! {r#"
		version = 1

		[[tool]]
		backend = "github"
		api_url = ""
		full_name = "owner/repo"
		lane = ""
		requested = "latest"
		tag_name = "{tag_name}"
		"#};
		std::fs::write(path, text).unwrap();
	}

	fn _config(lock_path: PathBuf) -> ConfigFile {
		let path = lock_path.with_file_name("outpost.toml");
		let text = indoc! {r#"
		[tools]
		"github:owner/repo" = "latest"
		"#};
		let config = Config::parse(&path, text).unwrap();
		ConfigFile {
			path,
			scope: ConfigScope::Project,
			lock_path,
			config,
		}
	}

	fn _tag_name<'a>(locks: &'a Locks, request: &ToolRequest) -> &'a str {
		match locks.tool(&request.lock_path, &request.tool.identity()) {
			Some(LockedTool::Github(tool)) => &tool.tag_name,
			_ => unreachable!(),
		}
	}

	#[test]
	fn finds_lock_by_request_lock_path() {
		let tmp = tempfile::tempdir().unwrap();
		let system = tmp.path().join("system/outpost.lock");
		let project = tmp.path().join("project/outpost.lock");
		_write_lock(&system, "v1.0.0");
		_write_lock(&project, "v2.0.0");
		let files = [_config(system), _config(project)];
		let locks = Locks::read(&files).unwrap();
		let requests = tool_request::requests(&files).unwrap();
		assert_eq!(_tag_name(&locks, &requests[0]), "v1.0.0");
		assert_eq!(_tag_name(&locks, &requests[1]), "v2.0.0");
	}

	#[test]
	fn reindexes_rows_after_retain() {
		let path = PathBuf::from("outpost.lock");
		let first: LockedTool = gh_lock(gh_identity("owner/first", "latest"), "v1.0.0").into();
		let second: LockedTool = gh_lock(gh_identity("owner/second", "latest"), "v2.0.0").into();
		let third: LockedTool = gh_lock(gh_identity("owner/third", "latest"), "v3.0.0").into();
		let mut locks = locks(vec![first.clone(), second.clone(), third.clone()]);
		locks.retain(|_, tool| *tool != first);
		// the entries after the dropped one moved up so they are found at their new positions
		assert_eq!(locks.tool(&path, &first.identity()), None);
		assert_eq!(locks.tool(&path, &second.identity()), Some(&second));
		assert_eq!(locks.tool(&path, &third.identity()), Some(&third));
	}

	#[test]
	fn writes_only_changed_and_writable_locks() {
		let tmp = tempfile::tempdir().unwrap();
		let untouched = tmp.path().join("untouched.lock");
		let changed = tmp.path().join("changed.lock");
		let registered = tmp.path().join("registered.lock");
		let kept: LockedTool = gh_lock(gh_identity("owner/repo", "latest"), "v1.0.0").into();
		let removed: LockedTool = gh_lock(gh_identity("owner/tool", "1"), "v1.0.0").into();
		let replaced: LockedTool = gh_lock(gh_identity("owner/repo", "latest"), "v1.1.0").into();
		let added: LockedTool = gh_lock(gh_identity("owner/tool", "2"), "v2.0.0").into();
		let lock = |tools: &[&LockedTool]| Lock {
			version: 1,
			tools: tools.iter().copied().cloned().collect(),
		};
		let mut locks = Locks::new(BTreeMap::from([
			(untouched.clone(), lock(&[&kept])),
			(changed.clone(), lock(&[&kept, &removed])),
			(registered.clone(), lock(&[&removed])),
		]));
		locks.retain(|_, tool| *tool != removed);
		locks.upsert(&untouched, kept);
		locks.upsert(&changed, replaced.clone());
		locks.upsert(&changed, added.clone());
		let writable = [&untouched, &changed];
		locks.write(&writable).unwrap();
		// an identical entry leaves its lock unchanged so it is not written
		assert!(!untouched.exists());
		assert_eq!(read_unverified(&changed).unwrap().tools, [replaced, added]);
		// a registered lock is not writable so it is never written
		assert!(!registered.exists());
		// only the written lock is reported, with the entries of one tool next to each other
		let changes = locks.changes(&writable);
		let [(path, changes)] = changes.as_slice() else {
			panic!("expected one changed lock");
		};
		let changes: Vec<String> = changes.iter().map(ToString::to_string).collect();
		assert_eq!(*path, &changed);
		assert_eq!(changes, [
			"~ github:owner/repo@latest (v1.0.0 -> v1.1.0)",
			"- github:owner/tool@1 (v1.0.0)",
			"+ github:owner/tool@2 (v2.0.0)",
		]);
	}

	#[cfg(windows)]
	#[test]
	fn rejects_nested_install_path() {
		let dir = tempfile::tempdir().unwrap();
		let text = indoc! {r#"
		version = 1

		[[tool]]
		backend = "github"
		api_url = ""
		full_name = "owner\\repo"
		lane = ""
		requested = "1.0.0"
		tag_name = "v1.0.0"
		"#};
		std::fs::write(dir.path().join("outpost.lock"), text).unwrap();
		let result = Locks::read(&[_config(dir.path().join("outpost.lock"))]);
		assert!(matches!(result, Err(LockError::InvalidInstallPath(_))));
	}

	#[test]
	fn allows_same_tool_at_one_install_path() {
		let dir = tempfile::tempdir().unwrap();
		let text = indoc! {r#"
		version = 1

		[[tool]]
		backend = "github"
		api_url = ""
		full_name = "owner/repo"
		lane = ""
		requested = "1.0.0"
		tag_name = "v1.0.0"

		[[tool]]
		backend = "github"
		api_url = ""
		full_name = "owner/repo"
		lane = ""
		requested = "latest"
		tag_name = "v1.0.0"
		"#};
		std::fs::write(dir.path().join("outpost.lock"), text).unwrap();
		assert!(Locks::read(&[_config(dir.path().join("outpost.lock"))]).is_ok());
	}

	#[test]
	fn rejects_different_tools_at_one_install_path() {
		let dir = tempfile::tempdir().unwrap();
		let text = indoc! {r#"
		version = 1

		[[tool]]
		backend = "github"
		api_url = ""
		full_name = "owner/repo.js"
		lane = ""
		requested = "1.0.0"
		tag_name = "v1.0.0"

		[[tool]]
		backend = "github"
		api_url = ""
		full_name = "owner/repo-js"
		lane = ""
		requested = "1.0.0"
		tag_name = "v1.0.0"
		"#};
		std::fs::write(dir.path().join("outpost.lock"), text).unwrap();
		let error = Locks::read(&[_config(dir.path().join("outpost.lock"))]).err().unwrap();
		assert!(matches!(error, LockError::ConflictingInstallPath { .. }));
		assert!(error.to_string().contains("github:owner/repo.js@1.0.0"), "{error}");
		assert!(error.to_string().contains("github:owner/repo-js@1.0.0"), "{error}");
	}

	#[test]
	fn rejects_different_versions_at_one_install_path() {
		let dir = tempfile::tempdir().unwrap();
		let text = indoc! {r#"
		version = 1

		[[tool]]
		backend = "github"
		api_url = ""
		full_name = "owner/repo"
		lane = ""
		requested = "latest"
		tag_name = "v1.0.0"

		[[tool]]
		backend = "github"
		api_url = ""
		full_name = "owner/repo"
		lane = ""
		requested = "1.0.0"
		tag_name = "1.0.0"
		"#};
		std::fs::write(dir.path().join("outpost.lock"), text).unwrap();
		let error = Locks::read(&[_config(dir.path().join("outpost.lock"))]).err().unwrap();
		assert!(matches!(error, LockError::ConflictingVersion { .. }));
		assert!(error.to_string().contains("shared by versions '1.0.0' and 'v1.0.0'"), "{error}");
	}

	#[test]
	fn rejects_different_tools_at_one_install_path_across_locks() {
		let dir = tempfile::tempdir().unwrap();
		let first = indoc! {r#"
		version = 1

		[[tool]]
		backend = "github"
		api_url = ""
		full_name = "owner/repo.js"
		lane = ""
		requested = "1.0.0"
		tag_name = "v1.0.0"
		"#};
		let second = indoc! {r#"
		version = 1

		[[tool]]
		backend = "github"
		api_url = ""
		full_name = "owner/repo-js"
		lane = ""
		requested = "1.0.0"
		tag_name = "v1.0.0"
		"#};
		let first_path = dir.path().join("a/outpost.lock");
		let second_path = dir.path().join("b/outpost.lock");
		for (path, text) in [(&first_path, first), (&second_path, second)] {
			std::fs::create_dir_all(path.parent().unwrap()).unwrap();
			std::fs::write(path, text).unwrap();
		}
		let error = Locks::read(&[_config(first_path.clone()), _config(second_path.clone())]).err().unwrap();
		assert!(matches!(error, LockError::ConflictingInstallPath { .. }));
		let lock_paths = format!("\n  in {}\n  in {}", first_path.display(), second_path.display());
		assert!(error.to_string().contains(&lock_paths), "{error}");
	}

	#[test]
	fn rejects_different_versions_at_one_install_path_across_locks() {
		let dir = tempfile::tempdir().unwrap();
		let first = indoc! {r#"
		version = 1

		[[tool]]
		backend = "github"
		api_url = ""
		full_name = "owner/repo"
		lane = ""
		requested = "latest"
		tag_name = "v1.0.0"
		"#};
		let second = indoc! {r#"
		version = 1

		[[tool]]
		backend = "github"
		api_url = ""
		full_name = "owner/repo"
		lane = ""
		requested = "1.0.0"
		tag_name = "1.0.0"
		"#};
		let first_path = dir.path().join("a/outpost.lock");
		let second_path = dir.path().join("b/outpost.lock");
		for (path, text) in [(&first_path, first), (&second_path, second)] {
			std::fs::create_dir_all(path.parent().unwrap()).unwrap();
			std::fs::write(path, text).unwrap();
		}
		let error = Locks::read(&[_config(first_path), _config(second_path)]).err().unwrap();
		assert!(matches!(error, LockError::ConflictingVersion { .. }));
		assert!(error.to_string().contains("shared by versions '1.0.0' and 'v1.0.0'"), "{error}");
	}
}

#[cfg(test)]
mod tests {
	use indoc::{formatdoc, indoc};

	use super::*;
	use crate::backend::_fixtures::{gh_identity, gh_lock};
	use crate::tools::version::Version;

	pub(super) fn _asset(target: LockTarget) -> GithubAsset {
		GithubAsset {
			targets: vec![target],
			url: "https://example.com/tool.tar.gz".to_owned(),
			size: 3,
			format: ArchiveFormat::TarGz,
			integrity: format!("sha256:{}", "0".repeat(64)),
		}
	}

	#[test]
	fn reads_missing_file_as_empty() {
		let dir = tempfile::tempdir().unwrap();
		assert!(read_unverified(&dir.path().join("outpost.lock")).unwrap().tools.is_empty());
	}

	#[test]
	fn reads_empty_file_as_empty() {
		let dir = tempfile::tempdir().unwrap();
		std::fs::write(dir.path().join("outpost.lock"), "").unwrap();
		assert!(read_unverified(&dir.path().join("outpost.lock")).unwrap().tools.is_empty());
	}

	#[test]
	fn rejects_unsupported_version() {
		let dir = tempfile::tempdir().unwrap();
		std::fs::write(dir.path().join("outpost.lock"), "version = 2\n").unwrap();
		assert!(matches!(read_unverified(&dir.path().join("outpost.lock")), Err(LockError::UnsupportedVersion(2))));
	}

	#[test]
	fn rejects_duplicate_identities() {
		let dir = tempfile::tempdir().unwrap();
		let text = indoc! {r#"
		version = 1

		[[tool]]
		backend = "github"
		api_url = ""
		full_name = "owner/repo"
		lane = ""
		requested = "1.0.0"
		tag_name = "v1.0.0"

		[[tool]]
		backend = "github"
		api_url = ""
		full_name = "owner/repo"
		lane = ""
		requested = "1.0.0"
		tag_name = "v1.0.1"
		"#};
		std::fs::write(dir.path().join("outpost.lock"), text).unwrap();
		let lock = read_unverified(&dir.path().join("outpost.lock")).unwrap();
		assert!(matches!(_check_tools(&lock.tools), Err(LockError::DuplicateIdentity(_))));
	}

	#[test]
	fn round_trips_entries() {
		let dir = tempfile::tempdir().unwrap();
		let mut locked = gh_lock(gh_identity("owner/repo", "2.20"), "2.20");
		locked.assets = vec![_asset(LockTarget::X86_64LinuxGnu), _asset(LockTarget::Aarch64Macos)];
		let lock = Lock {
			version: 1,
			tools: vec![locked.into()],
		};
		write(&dir.path().join("outpost.lock"), &lock).unwrap();
		assert_eq!(read_unverified(&dir.path().join("outpost.lock")).unwrap().tools, lock.tools);
	}

	#[test]
	fn writes_sorted_entries() {
		let dir = tempfile::tempdir().unwrap();
		let z_repo = gh_identity("z/repo", "1");
		let a_cli = gh_identity("a/repo", "cli/1");
		let a_repo = gh_identity("a/repo", "2");
		let lock = Lock {
			version: 1,
			tools: vec![
				gh_lock(z_repo.clone(), "1").into(),
				gh_lock(a_cli.clone(), "1").into(),
				gh_lock(a_repo.clone(), "2").into(),
			],
		};
		write(&dir.path().join("outpost.lock"), &lock).unwrap();
		let lock = read_unverified(&dir.path().join("outpost.lock")).unwrap();
		let order: Vec<Identity> = lock.tools.iter().map(LockedTool::identity).collect();
		assert_eq!(order, vec![Identity::Github(a_repo), Identity::Github(a_cli), Identity::Github(z_repo)]);
	}

	#[test]
	fn writes_array_of_tables() {
		let dir = tempfile::tempdir().unwrap();
		let mut locked = gh_lock(gh_identity("owner/repo", "2.20"), "2.20");
		locked.assets = vec![_asset(LockTarget::X86_64WindowsMsvc)];
		let lock = Lock {
			version: 1,
			tools: vec![locked.into()],
		};
		write(&dir.path().join("outpost.lock"), &lock).unwrap();
		let text = std::fs::read_to_string(dir.path().join("outpost.lock")).unwrap();
		let expected = formatdoc! {r#"
		version = 1

		[[tool]]
		backend = "github"
		api_url = ""
		full_name = "owner/repo"
		lane = ""
		requested = "2.20"
		tag_name = "2.20"

		[[tool.asset]]
		targets = ["x86_64-windows-msvc"]
		url = "https://example.com/tool.tar.gz"
		size = 3
		format = "tar_gz"
		integrity = "sha256:{sha256}"
		"#, sha256 = "0".repeat(64)};
		assert_eq!(text, expected);
	}

	#[test]
	fn writes_no_assets_when_empty() {
		let dir = tempfile::tempdir().unwrap();
		let lock = Lock {
			version: 1,
			tools: vec![LockedTool::Node(NodeLock {
				identity: NodeIdentity {
					requested: Version::parse("24"),
				},
				version: "v24.1.0".to_owned(),
				assets: Vec::new(),
			})],
		};
		write(&dir.path().join("outpost.lock"), &lock).unwrap();
		let text = std::fs::read_to_string(dir.path().join("outpost.lock")).unwrap();
		assert!(!text.contains("asset"), "{text}");
	}

	#[test]
	fn writes_aqua_vars_and_files() {
		let dir = tempfile::tempdir().unwrap();
		// the second asset has no size or integrity
		let text = formatdoc! {r#"
		version = 1

		[[tool]]
		backend = "aqua"
		name = "owner/tool"
		requested = "latest"
		version = "v1.0.0"

		[tool.vars]
		channel = "stable"

		[[tool.asset]]
		targets = ["x86_64-linux-gnu"]
		url = "https://example.com/tool.tar.gz"
		size = 3
		format = "tar_gz"
		integrity = "sha256:{sha256}"

		[tool.asset.files]
		tool = "tool-1.0.0/bin/tool"
		tool-server = "tool-1.0.0/bin/server"
		toolx = "tool-1.0.0/bin/tool"

		[[tool.asset]]
		targets = ["x86_64-windows-msvc"]
		url = "https://example.com/tool.zip"
		format = "zip"
		integrity = ""

		[tool.asset.files]
		tool = "tool.exe"
		"#, sha256 = "0".repeat(64)};
		std::fs::write(dir.path().join("outpost.lock"), &text).unwrap();
		let lock = read_unverified(&dir.path().join("outpost.lock")).unwrap();
		assert!(_check_tools(&lock.tools).is_ok());
		write(&dir.path().join("outpost.lock"), &lock).unwrap();
		assert_eq!(std::fs::read_to_string(dir.path().join("outpost.lock")).unwrap(), text);
	}

	#[test]
	fn writes_one_line_per_npm_package() {
		let dir = tempfile::tempdir().unwrap();
		let text = indoc! {r#"
		version = 1

		[[tool]]
		backend = "npm"
		git = ""
		registry = ""
		name = "@scope/tool"
		allow_scripts = false
		requested = "2"
		version = "2.6.1"
		lockfile_version = 3

		[tool.npm_packages]
		"node_modules/@scope/tool" = { version = "2.6.1", integrity = "sha512-AA==", bundleDependencies = ["debug", "ms"], dependencies = { debug = "^4.4.0", ms = "^2.1.3", string-width-cjs = "npm:string-width@^4.2.0" }, bin = { tool = "bin/tool" }, optionalDependencies = { "@scope/tool-linux-x64" = "2.6.1" } }
		"node_modules/@scope/tool/node_modules/@scope/tool-linux-x64" = { version = "2.6.1", integrity = "sha512-BB==", cpu = ["x64"], libc = ["glibc"], optional = true, os = ["linux"] }
		"node_modules/@scope/tool/node_modules/debug" = { version = "4.4.3", inBundle = true, dependencies = { ms = "^2.1.3" }, peerDependenciesMeta = { supports-color = { optional = true } } }
		"node_modules/@scope/tool/node_modules/ms" = { version = "2.1.3", inBundle = true }
		"node_modules/@scope/tool/node_modules/string-width-cjs" = { name = "string-width", version = "4.2.3", integrity = "sha512-CC==" }
		"#};
		std::fs::write(dir.path().join("outpost.lock"), text).unwrap();
		let lock = read_unverified(&dir.path().join("outpost.lock")).unwrap();
		write(&dir.path().join("outpost.lock"), &lock).unwrap();
		assert_eq!(std::fs::read_to_string(dir.path().join("outpost.lock")).unwrap(), text);
	}

	#[test]
	fn writes_one_line_per_pypi_package() {
		let dir = tempfile::tempdir().unwrap();
		let text = indoc! {r#"
		version = 1

		[[tool]]
		backend = "pypi"
		git = ""
		index = ""
		name = "my-tool"
		extras = []
		requested = ">=24,<25"
		version = "24.1.0"
		python_version = "3.14"

		[tool.pypi_packages]
		"colorama==0.4.6 ; sys_platform == 'win32'" = ["sha256:aa"]
		"my-tool==24.1.0" = ["sha256:bb", "sha256:cc"]
		"#};
		std::fs::write(dir.path().join("outpost.lock"), text).unwrap();
		let lock = read_unverified(&dir.path().join("outpost.lock")).unwrap();
		write(&dir.path().join("outpost.lock"), &lock).unwrap();
		assert_eq!(std::fs::read_to_string(dir.path().join("outpost.lock")).unwrap(), text);
	}

	#[test]
	fn leaves_no_temp_file() {
		let dir = tempfile::tempdir().unwrap();
		write(&dir.path().join("outpost.lock"), &Lock::default()).unwrap();
		assert!(!dir.path().join("outpost.lock.tmp").exists());
	}

	#[test]
	fn acquire_is_exclusive() {
		let dir = tempfile::tempdir().unwrap();
		let _first = acquire(dir.path()).unwrap();
		assert!(matches!(acquire(dir.path()), Err(LockError::Busy)));
	}

	#[test]
	fn acquire_releases_on_drop() {
		let dir = tempfile::tempdir().unwrap();
		drop(acquire(dir.path()).unwrap());
		assert!(acquire(dir.path()).is_ok());
	}
}

#[cfg(test)]
mod asset_tests {
	use indoc::{formatdoc, indoc};

	use super::tests::_asset;
	use super::*;
	use crate::backend::_fixtures::{gh_identity, gh_lock};

	#[test]
	fn rejects_invalid_integrity() {
		let dir = tempfile::tempdir().unwrap();
		for integrity in ["", "0123abcd", "md5:0123abcd", "sha256:0123abcd", "sha512:0123abcd"] {
			let text = formatdoc! {r#"
			version = 1

			[[tool]]
			backend = "node"
			requested = "24"
			version = "v24.1.0"

			[[tool.asset]]
			targets = ["x86_64-linux-gnu"]
			url = "https://example.com/node.tar.xz"
			size = 3
			format = "tar_xz"
			integrity = "{integrity}"
			"#};
			std::fs::write(dir.path().join("outpost.lock"), text).unwrap();
			let lock = read_unverified(&dir.path().join("outpost.lock")).unwrap();
			let error = _check_tools(&lock.tools).err().unwrap();
			let is_rejected = matches!(&error, LockError::InvalidIntegrity { integrity: value, .. } if value == integrity);
			assert!(is_rejected, "{error}");
		}
	}

	#[test]
	fn resolves_empty_integrity_unverified() {
		let dir = tempfile::tempdir().unwrap();
		let text = indoc! {r#"
		version = 1

		[[tool]]
		backend = "github"
		api_url = ""
		full_name = "owner/repo"
		lane = ""
		requested = "1"
		tag_name = "v1.0.0"

		[[tool.asset]]
		targets = ["x86_64-linux-gnu"]
		url = "https://example.com/tool.tar.xz"
		size = 3
		format = "tar_xz"
		integrity = ""
		"#};
		std::fs::write(dir.path().join("outpost.lock"), text).unwrap();
		let lock = read_unverified(&dir.path().join("outpost.lock")).unwrap();
		assert!(_check_tools(&lock.tools).is_ok());
		let asset = lock.tools[0].asset_for(LockTarget::X86_64LinuxGnu).unwrap();
		assert_eq!((lock.tools[0].version(), asset.digest()), ("v1.0.0", None));
	}

	#[test]
	fn rejects_missing_targets() {
		let dir = tempfile::tempdir().unwrap();
		let text = formatdoc! {r#"
		version = 1

		[[tool]]
		backend = "node"
		requested = "24"
		version = "v24.1.0"

		[[tool.asset]]
		targets = []
		url = "https://example.com/node.tar.xz"
		size = 3
		format = "tar_xz"
		integrity = "sha256:{sha256}"
		"#, sha256 = "0".repeat(64)};
		std::fs::write(dir.path().join("outpost.lock"), text).unwrap();
		let lock = read_unverified(&dir.path().join("outpost.lock")).unwrap();
		assert!(matches!(_check_tools(&lock.tools), Err(LockError::MissingTargets(_))));
	}

	#[test]
	fn rejects_target_in_two_assets() {
		let dir = tempfile::tempdir().unwrap();
		let text = formatdoc! {r#"
		version = 1

		[[tool]]
		backend = "node"
		requested = "24"
		version = "v24.1.0"

		[[tool.asset]]
		targets = ["x86_64-macos", "aarch64-macos"]
		url = "https://example.com/node-universal.tar.xz"
		size = 3
		format = "tar_xz"
		integrity = "sha256:{sha256}"

		[[tool.asset]]
		targets = ["aarch64-macos"]
		url = "https://example.com/node-arm64.tar.xz"
		size = 3
		format = "tar_xz"
		integrity = "sha256:{sha256}"
		"#, sha256 = "0".repeat(64)};
		std::fs::write(dir.path().join("outpost.lock"), text).unwrap();
		let lock = read_unverified(&dir.path().join("outpost.lock")).unwrap();
		let error = _check_tools(&lock.tools).err().unwrap();
		let duplicate = matches!(error, LockError::DuplicateTarget { target, .. } if target == LockTarget::Aarch64Macos);
		assert!(duplicate, "{error}");
		assert!(error.to_string().contains("target aarch64-macos of 'core:node@24'"), "{error}");
	}

	#[test]
	fn selects_asset_for_target() {
		let mut locked = gh_lock(gh_identity("owner/repo", "2.20"), "2.20");
		locked.assets = vec![_asset(LockTarget::Aarch64Macos)];
		let tool: LockedTool = locked.into();
		let asset = tool.asset_for(LockTarget::Aarch64Macos).unwrap();
		let expected = ResolvedAsset {
			url: "https://example.com/tool.tar.gz".to_owned(),
			size: Some(3),
			format: ArchiveFormat::TarGz,
			integrity: format!("sha256:{}", "0".repeat(64)),
			strip_wrappers: true,
			files: None,
		};
		assert_eq!(asset, expected);
		// another target has no asset, so it fails
		let error = tool.asset_for(LockTarget::X86_64LinuxGnu).err().unwrap();
		let no_asset = matches!(error, LockError::NoAsset { target, .. } if target == LockTarget::X86_64LinuxGnu);
		assert!(no_asset, "{error}");
	}

	#[test]
	fn rejects_invalid_file_entries() {
		let dir = tempfile::tempdir().unwrap();
		let cases = [
			("", "tool"),
			(".", "tool"),
			("..", "tool"),
			("bin/tool", "tool"),
			("tool", ""),
			("tool", "/bin/tool"),
			("tool", "../tool"),
			("tool", "bin/../../tool"),
			("tool", r"..\tool"),
			("tool", "C:/tool"),
		];
		for (command, path) in cases {
			let text = formatdoc! {r#"
			version = 1

			[[tool]]
			backend = "aqua"
			name = "owner/tool"
			requested = "latest"
			version = "v1.0.0"

			[[tool.asset]]
			targets = ["x86_64-linux-gnu"]
			url = "https://example.com/tool.tar.gz"
			format = "tar_gz"
			integrity = ""

			[tool.asset.files]
			'{command}' = '{path}'
			"#};
			std::fs::write(dir.path().join("outpost.lock"), text).unwrap();
			let lock = read_unverified(&dir.path().join("outpost.lock")).unwrap();
			let error = _check_tools(&lock.tools).err().unwrap();
			let invalid_entry = matches!(&error, LockError::InvalidFileEntry { command: c, path: p, .. } if c == command && p == path);
			assert!(invalid_entry, "{error}");
		}
	}
}

#[cfg(test)]
mod target_tests {
	use super::*;

	#[test]
	fn maps_supported_platforms() {
		let target = |os, arch, libc| Target { os, arch, libc };
		assert_eq!(LockTarget::from_target(&target("macos", "aarch64", "")), Some(LockTarget::Aarch64Macos));
		assert_eq!(LockTarget::from_target(&target("linux", "x86_64", "musl")), Some(LockTarget::X86_64LinuxMusl));
		assert_eq!(LockTarget::from_target(&target("linux", "arm", "gnu")), None);
		assert_eq!(LockTarget::from_target(&target("freebsd", "x86_64", "")), None);
	}
}
