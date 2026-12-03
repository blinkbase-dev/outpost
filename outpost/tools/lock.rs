use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::backend::_asset_selection::Target;
use crate::backend::_backend::ArchiveFormat;
use crate::backend::java::{self, JavaDistribution};
use crate::backend::python::{self, PythonVariant, PythonX86_64Level};
use crate::backend::{github, node};
use crate::config::loader::ConfigFile;
use crate::tools::archive::{GithubResolution, JavaResolution, NodeResolution, PythonResolution, ToolResolution};
use crate::tools::version::Version;

pub(crate) fn read(path: &Path) -> Result<Lock, LockError> {
	let lock = read_unverified(path)?;
	let mut identities = HashSet::new();
	let mut tool_by_install_path: HashMap<PathBuf, &LockedTool> = HashMap::new();
	for tool in &lock.tools {
		let identity = tool.identity();
		if !identities.insert(identity.clone()) {
			return Err(LockError::DuplicateIdentity(identity));
		}
		// each target installs from exactly one asset
		let mut targets = HashSet::new();
		for asset in tool.assets() {
			if !asset.integrity.is_empty() && asset.digest().is_none() {
				return Err(LockError::InvalidIntegrity(asset.integrity.clone()));
			}
			if asset.targets.is_empty() {
				return Err(LockError::MissingTargets(identity));
			}
			if let Some(target) = asset.targets.iter().find(|target| !targets.insert(**target)) {
				return Err(LockError::DuplicateTarget { identity, target: *target });
			}
		}
		// a hand-edited lock can hold backslashes, and they nest the path on windows
		let install_path = tool.install_path();
		if !valid_install_path(&install_path) {
			return Err(LockError::InvalidInstallPath(install_path));
		}
		match tool_by_install_path.get(&install_path) {
			Some(existing) if !existing.install_prefix_matches(tool) => {
				return Err(LockError::ConflictingInstallPath {
					path: install_path,
					existing: existing.identity().to_string(),
					incoming: identity.to_string(),
				});
			}
			Some(existing) if existing.version() != tool.version() => {
				return Err(LockError::ConflictingVersion {
					path: install_path,
					existing: existing.version().to_owned(),
					incoming: tool.version().to_owned(),
				});
			}
			Some(_) => {}
			None => {
				tool_by_install_path.insert(install_path, tool);
			}
		}
	}
	Ok(lock)
}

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
					LockedTool::Github(lock) => lock.full_name.make_ascii_lowercase(),
					LockedTool::Java(_) | LockedTool::Node(_) | LockedTool::Python(_) => {}
				}
			}
			Ok(lock)
		}
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Lock::default()),
		Err(error) => Err(error.into()),
	}
}

pub(crate) fn valid_install_path(path: &Path) -> bool {
	let mut components = path.components();
	matches!(components.next(), Some(Component::Normal(_))) && matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

pub(crate) fn write(path: &Path, lock: &Lock) -> Result<(), LockError> {
	let mut tools: Vec<&LockedTool> = lock.tools.iter().collect();
	tools.sort();
	let text = toml::to_string_pretty(&LockRef { version: lock.version, tools })?;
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
	lock_by_identity: HashMap<PathBuf, HashMap<Identity, usize>>,
	changed: BTreeSet<PathBuf>,
}

impl Locks {
	pub(crate) fn read(files: &[ConfigFile]) -> Result<Self, LockError> {
		let mut lock_by_path = BTreeMap::new();
		for file in files {
			if !lock_by_path.contains_key(&file.lock_path) {
				lock_by_path.insert(file.lock_path.clone(), read(&file.lock_path)?);
			}
		}
		Ok(Self::new(lock_by_path))
	}

	pub(crate) fn new(lock_by_path: BTreeMap<PathBuf, Lock>) -> Self {
		let mut lock_by_identity: HashMap<PathBuf, HashMap<Identity, usize>> = HashMap::new();
		for (path, lock) in &lock_by_path {
			let index = lock_by_identity.entry(path.clone()).or_default();
			for (position, tool) in lock.tools.iter().enumerate() {
				index.insert(tool.identity(), position);
			}
		}
		Self {
			lock_by_path,
			lock_by_identity,
			changed: BTreeSet::new(),
		}
	}

	pub(crate) fn get(&self, path: &PathBuf, identity: &Identity) -> Option<&LockedTool> {
		let position = self.lock_by_identity.get(path)?.get(identity)?;
		Some(&self.lock_by_path[path].tools[*position])
	}

	// a row replaces the row of the same tool and marks the lock only when it differs
	pub(crate) fn upsert(&mut self, path: &PathBuf, row: LockedTool) {
		let (Some(lock), Some(index)) = (self.lock_by_path.get_mut(path), self.lock_by_identity.get_mut(path)) else {
			unreachable!("every request's lock is read before install");
		};
		let identity = row.identity();
		match index.get(&identity).copied() {
			Some(position) if lock.tools[position] == row => return,
			Some(position) => lock.tools[position] = row,
			None => {
				index.insert(identity, lock.tools.len());
				lock.tools.push(row);
			}
		}
		self.changed.insert(path.clone());
	}

	pub(crate) fn retain(&mut self, mut keep: impl FnMut(&PathBuf, &LockedTool) -> bool) {
		for (path, lock) in &mut self.lock_by_path {
			let len = lock.tools.len();
			lock.tools.retain(|tool| keep(path, tool));
			if lock.tools.len() != len {
				// reindex because dropped rows shift the positions after them
				let index = self.lock_by_identity.entry(path.clone()).or_default();
				index.clear();
				for (position, tool) in lock.tools.iter().enumerate() {
					index.insert(tool.identity(), position);
				}
				self.changed.insert(path.clone());
			}
		}
	}

	// only changed locks are written so a config without tools never gets an empty lock
	pub(crate) fn write(&self, writable: &[&PathBuf]) -> Result<(), LockError> {
		for path in self.changed.iter().filter(|path| writable.contains(path)) {
			write(path, &self.lock_by_path[path])?;
		}
		Ok(())
	}

	pub(crate) fn iter(&self) -> impl Iterator<Item = (&PathBuf, &Lock)> {
		self.lock_by_path.iter()
	}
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

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Identity {
	Github {
		api_url: String,
		full_name: String,
		lane: String,
		version: Version,
	},
	Java {
		distribution: JavaDistribution,
		version: Version,
	},
	Node {
		version: Version,
	},
	Python {
		variant: PythonVariant,
		x86_64_level: PythonX86_64Level,
		version: Version,
	},
}

impl Identity {
	// identifies a tool across versions and variants, so shim building rejects a name only when
	// different tools provide the same binary
	pub(crate) fn identity_key(&self) -> String {
		match self {
			Self::Github { api_url, full_name, lane, .. } => format!("github:{api_url}:{full_name}@{lane}"),
			Self::Java { .. } => "core:java".to_owned(),
			Self::Node { .. } => "core:node".to_owned(),
			Self::Python { .. } => "core:python".to_owned(),
		}
	}

	// identifies a tool across versions only, so shim resolution reports a missing install only
	// when the same variant is installed at another version
	pub(crate) fn variant_key(&self) -> String {
		match self {
			Self::Java { distribution, .. } => format!("core:java@{distribution}-"),
			Self::Python { variant, .. } if *variant != PythonVariant::Default => format!("core:python+{variant}"),
			_ => self.identity_key(),
		}
	}
}

impl fmt::Display for Identity {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Github {
				api_url,
				full_name,
				lane,
				version,
			} => {
				write!(f, "github:{full_name}@{}", version.display_with_lane(lane))?;
				if !api_url.is_empty() {
					write!(f, " ({api_url})")?;
				}
				Ok(())
			}
			Self::Java { distribution, version } => write!(f, "core:java@{}", version.display_with_lane(&format!("{distribution}-"))),
			Self::Node { version } => write!(f, "core:node@{version}"),
			Self::Python { variant, version, .. } => write!(f, "core:{}@{version}", python::full_name(*variant)),
		}
	}
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(tag = "backend", rename_all = "lowercase")]
pub(crate) enum LockedTool {
	Github(GithubLock),
	Java(JavaLock),
	Node(NodeLock),
	Python(PythonLock),
}

impl LockedTool {
	pub(crate) fn identity(&self) -> Identity {
		match self {
			Self::Github(lock) => Identity::Github {
				api_url: lock.api_url.clone(),
				full_name: lock.full_name.clone(),
				lane: lock.lane.clone(),
				version: lock.requested.clone(),
			},
			Self::Java(lock) => Identity::Java {
				distribution: lock.distribution,
				version: lock.requested.clone(),
			},
			Self::Node(lock) => Identity::Node {
				version: lock.requested.clone(),
			},
			Self::Python(lock) => Identity::Python {
				variant: lock.variant,
				x86_64_level: lock.x86_64_level,
				version: lock.requested.clone(),
			},
		}
	}

	pub(crate) fn version(&self) -> &str {
		match self {
			Self::Github(lock) => &lock.tag_name,
			Self::Java(lock) => &lock.version,
			Self::Node(lock) => &lock.version,
			Self::Python(lock) => &lock.version,
		}
	}

	pub(crate) fn install_path(&self) -> PathBuf {
		match self {
			Self::Github(lock) => github::install_path(&lock.api_url, &lock.full_name, &lock.tag_name),
			Self::Java(lock) => java::install_path(lock.distribution, &lock.version),
			Self::Node(lock) => node::install_path(&lock.version),
			Self::Python(lock) => python::install_path(lock.variant, lock.x86_64_level, &lock.version, &lock.build),
		}
	}

	fn install_prefix_matches(&self, other: &Self) -> bool {
		match (self, other) {
			(Self::Github(lock), Self::Github(other)) => lock.api_url == other.api_url && lock.full_name == other.full_name,
			(Self::Java(_), Self::Java(_)) => true,
			(Self::Node(_), Self::Node(_)) => true,
			(Self::Python(_), Self::Python(_)) => true,
			_ => false,
		}
	}

	pub(crate) fn assets(&self) -> &[LockedAsset] {
		match self {
			Self::Github(lock) => &lock.assets,
			Self::Java(lock) => &lock.assets,
			Self::Node(lock) => &lock.assets,
			Self::Python(lock) => &lock.assets,
		}
	}

	// reuse the locked resolution for this target
	pub(crate) fn resolution(&self, target: LockTarget) -> Option<ToolResolution> {
		let asset = self.assets().iter().find(|asset| asset.targets.contains(&target))?;
		let sha256 = match asset.digest() {
			Some(("sha256", sha256)) => sha256,
			// an asset published without a digest installs unverified
			None if asset.integrity.is_empty() => "",
			// a resolution holds only sha256, so an asset locked with another algorithm is resolved again
			_ => return None,
		};
		Some(match self {
			Self::Github(lock) => ToolResolution::Github(GithubResolution {
				tag_name: lock.tag_name.clone(),
				url: asset.url.clone(),
				size: asset.size,
				format: asset.format.clone(),
				sha256: sha256.to_owned(),
			}),
			Self::Java(lock) => ToolResolution::Java(JavaResolution {
				version: lock.version.clone(),
				url: asset.url.clone(),
				size: asset.size,
				format: asset.format.clone(),
				sha256: sha256.to_owned(),
			}),
			Self::Node(lock) => ToolResolution::Node(NodeResolution {
				version: lock.version.clone(),
				url: asset.url.clone(),
				size: asset.size,
				format: asset.format.clone(),
				sha256: sha256.to_owned(),
			}),
			Self::Python(lock) => ToolResolution::Python(PythonResolution {
				version: lock.version.clone(),
				build: lock.build.clone(),
				url: asset.url.clone(),
				size: asset.size,
				format: asset.format.clone(),
				sha256: sha256.to_owned(),
			}),
		})
	}
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct GithubLock {
	#[serde(default)]
	pub(crate) api_url: String,
	pub(crate) full_name: String,
	pub(crate) lane: String,
	pub(crate) requested: Version,
	pub(crate) tag_name: String,
	#[serde(default, rename = "asset", skip_serializing_if = "Vec::is_empty")]
	pub(crate) assets: Vec<LockedAsset>,
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct JavaLock {
	pub(crate) distribution: JavaDistribution,
	pub(crate) requested: Version,
	pub(crate) version: String,
	#[serde(default, rename = "asset", skip_serializing_if = "Vec::is_empty")]
	pub(crate) assets: Vec<LockedAsset>,
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct NodeLock {
	pub(crate) requested: Version,
	pub(crate) version: String,
	#[serde(default, rename = "asset", skip_serializing_if = "Vec::is_empty")]
	pub(crate) assets: Vec<LockedAsset>,
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct PythonLock {
	pub(crate) variant: PythonVariant,
	pub(crate) x86_64_level: PythonX86_64Level,
	pub(crate) requested: Version,
	pub(crate) version: String,
	pub(crate) build: String,
	#[serde(default, rename = "asset", skip_serializing_if = "Vec::is_empty")]
	pub(crate) assets: Vec<LockedAsset>,
}

// supported integrity algorithms and their hex digest lengths
const INTEGRITY_ALGORITHMS: [(&str, usize); 1] = [("sha256", 64)];

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct LockedAsset {
	pub(crate) targets: Vec<LockTarget>, // one file can serve several targets, as universal macos builds do
	pub(crate) url: String,
	pub(crate) size: u64,
	pub(crate) format: ArchiveFormat,
	pub(crate) integrity: String,
}

impl LockedAsset {
	pub(crate) fn new(target: LockTarget, url: String, size: u64, format: ArchiveFormat, algorithm: &str, hex: &str) -> Self {
		Self {
			targets: vec![target],
			url,
			size,
			format,
			integrity: if hex.is_empty() { String::new() } else { format!("{algorithm}:{hex}") },
		}
	}

	// the algorithm and hex of a well-formed integrity
	pub(crate) fn digest(&self) -> Option<(&str, &str)> {
		let (algorithm, hex) = self.integrity.split_once(':')?;
		let (_, length) = INTEGRITY_ALGORITHMS.iter().find(|(name, _)| *name == algorithm)?;
		(hex.len() == *length && hex.bytes().all(|byte| byte.is_ascii_hexdigit())).then_some((algorithm, hex))
	}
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
	pub(crate) fn current() -> Result<Self, LockError> {
		let target = Target::current();
		Self::from_target(&target).ok_or_else(|| LockError::UnsupportedPlatform {
			os: target.os.to_owned(),
			arch: target.arch.to_owned(),
			libc: target.libc.to_owned(),
		})
	}

	// other platforms fail rather than install a tool without a locked asset
	fn from_target(target: &Target) -> Option<Self> {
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
	Serialize(toml::ser::Error),
	Busy,
	UnsupportedPlatform { os: String, arch: String, libc: String },
	UnsupportedVersion(u32),
	DuplicateIdentity(Identity),
	InvalidIntegrity(String),
	MissingTargets(Identity),
	DuplicateTarget { identity: Identity, target: LockTarget },
	InvalidInstallPath(PathBuf),
	ConflictingInstallPath { path: PathBuf, existing: String, incoming: String },
	ConflictingVersion { path: PathBuf, existing: String, incoming: String },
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

impl From<toml::ser::Error> for LockError {
	fn from(error: toml::ser::Error) -> Self {
		Self::Serialize(error)
	}
}

impl fmt::Display for LockError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Io(error) => write!(f, "lock file io failed: {error}"),
			Self::Parse(error) => write!(f, "lock file parse failed: {error}"),
			Self::Serialize(error) => write!(f, "lock file serialize failed: {error}"),
			Self::Busy => write!(f, "another outpost install is already running"),
			Self::UnsupportedPlatform { os, arch, libc } if libc.is_empty() => write!(f, "unsupported platform {arch}-{os}"),
			Self::UnsupportedPlatform { os, arch, libc } => write!(f, "unsupported platform {arch}-{os}-{libc}"),
			Self::UnsupportedVersion(version) => write!(f, "unsupported lock version {version}, expected 1"),
			Self::DuplicateIdentity(identity) => write!(f, "duplicate tool '{identity}' in lock"),
			Self::InvalidIntegrity(integrity) => {
				let algorithms = INTEGRITY_ALGORITHMS.map(|(name, _)| name).join("|");
				write!(f, "invalid integrity '{integrity}' in lock, expected {algorithms}:<hex>")
			}
			Self::MissingTargets(identity) => write!(f, "asset of '{identity}' has no targets in lock"),
			Self::DuplicateTarget { identity, target } => write!(f, "target {target} of '{identity}' is in more than one asset in lock"),
			Self::InvalidInstallPath(path) => write!(f, "invalid install path '{}' in lock", path.display()),
			Self::ConflictingInstallPath { path, existing, incoming } => {
				write!(f, "install path '{}' is shared by '{existing}' and '{incoming}' in lock", path.display())
			}
			Self::ConflictingVersion { path, existing, incoming } => {
				write!(f, "install path '{}' is shared by versions '{incoming}' and '{existing}' in lock", path.display())
			}
		}
	}
}

impl std::error::Error for LockError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		match self {
			Self::Io(error) => Some(error),
			Self::Parse(error) => Some(error),
			Self::Serialize(error) => Some(error),
			Self::Busy => None,
			Self::UnsupportedPlatform { .. } => None,
			Self::UnsupportedVersion(_) => None,
			Self::DuplicateIdentity(_) => None,
			Self::InvalidIntegrity(_) => None,
			Self::MissingTargets(_) => None,
			Self::DuplicateTarget { .. } => None,
			Self::InvalidInstallPath(_) => None,
			Self::ConflictingInstallPath { .. } => None,
			Self::ConflictingVersion { .. } => None,
		}
	}
}

#[cfg(test)]
mod locks_tests {
	use indoc::{formatdoc, indoc};

	use super::*;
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
		match locks.get(&request.lock_path, &request.tool.identity()) {
			Some(LockedTool::Github(tool)) => &tool.tag_name,
			_ => unreachable!(),
		}
	}

	fn _locked(full_name: &str, tag_name: &str) -> LockedTool {
		LockedTool::Github(GithubLock {
			api_url: String::new(),
			full_name: full_name.to_owned(),
			lane: String::new(),
			requested: Version::parse("latest"),
			tag_name: tag_name.to_owned(),
			assets: Vec::new(),
		})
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
		let first = _locked("owner/first", "v1.0.0");
		let second = _locked("owner/second", "v2.0.0");
		let third = _locked("owner/third", "v3.0.0");
		let tools = vec![first.clone(), second.clone(), third.clone()];
		let mut locks = Locks::new(BTreeMap::from([(path.clone(), Lock { version: 1, tools })]));
		locks.retain(|_, tool| *tool != first);
		// the rows after the dropped one moved up so they are found at their new positions
		assert_eq!(locks.get(&path, &first.identity()), None);
		assert_eq!(locks.get(&path, &second.identity()), Some(&second));
		assert_eq!(locks.get(&path, &third.identity()), Some(&third));
	}

	#[test]
	fn writes_only_changed_and_writable_locks() {
		let tmp = tempfile::tempdir().unwrap();
		let untouched = tmp.path().join("untouched.lock");
		let changed = tmp.path().join("changed.lock");
		let registered = tmp.path().join("registered.lock");
		let row = _locked("owner/repo", "v1.0.0");
		let mut locks = Locks::new(BTreeMap::from([
			(untouched.clone(), Lock {
				version: 1,
				tools: vec![row.clone()],
			}),
			(changed.clone(), Lock::default()),
			(registered.clone(), Lock::default()),
		]));
		for path in [&untouched, &changed, &registered] {
			locks.upsert(path, row.clone());
		}
		locks.write(&[&untouched, &changed]).unwrap();
		// an identical row leaves its lock unchanged so it is not written
		assert!(!untouched.exists());
		assert_eq!(read(&changed).unwrap().tools, [row]);
		// a registered lock is not writable so it is never written
		assert!(!registered.exists());
	}
}

#[cfg(test)]
mod tests {
	use indoc::{formatdoc, indoc};

	use super::*;

	pub(super) fn _asset(target: LockTarget) -> LockedAsset {
		LockedAsset::new(
			target,
			"https://example.com/tool.tar.gz".to_owned(),
			3,
			ArchiveFormat::TarGz,
			"sha256",
			&"0".repeat(64),
		)
	}

	#[test]
	fn reads_missing_file_as_empty() {
		let dir = tempfile::tempdir().unwrap();
		assert!(read(&dir.path().join("outpost.lock")).unwrap().tools.is_empty());
	}

	#[test]
	fn reads_empty_file_as_empty() {
		let dir = tempfile::tempdir().unwrap();
		std::fs::write(dir.path().join("outpost.lock"), "").unwrap();
		assert!(read(&dir.path().join("outpost.lock")).unwrap().tools.is_empty());
	}

	#[test]
	fn rejects_unsupported_version() {
		let dir = tempfile::tempdir().unwrap();
		std::fs::write(dir.path().join("outpost.lock"), "version = 2\n").unwrap();
		assert!(matches!(read(&dir.path().join("outpost.lock")), Err(LockError::UnsupportedVersion(2))));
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
		assert!(matches!(read(&dir.path().join("outpost.lock")), Err(LockError::DuplicateIdentity(_))));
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
		assert!(matches!(read(&dir.path().join("outpost.lock")), Err(LockError::InvalidInstallPath(_))));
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
		assert!(read(&dir.path().join("outpost.lock")).is_ok());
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
		let error = read(&dir.path().join("outpost.lock")).err().unwrap();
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
		let error = read(&dir.path().join("outpost.lock")).err().unwrap();
		assert!(matches!(error, LockError::ConflictingVersion { .. }));
		assert!(error.to_string().contains("shared by versions '1.0.0' and 'v1.0.0'"), "{error}");
	}

	#[test]
	fn round_trips_entries() {
		let dir = tempfile::tempdir().unwrap();
		let lock = Lock {
			version: 1,
			tools: vec![LockedTool::Github(GithubLock {
				api_url: String::new(),
				full_name: "owner/repo".to_owned(),
				lane: String::new(),
				requested: Version::parse("2.20"),
				tag_name: "2.20".to_owned(),
				assets: vec![_asset(LockTarget::X86_64LinuxGnu), _asset(LockTarget::Aarch64Macos)],
			})],
		};
		write(&dir.path().join("outpost.lock"), &lock).unwrap();
		assert_eq!(read(&dir.path().join("outpost.lock")).unwrap().tools, lock.tools);
	}

	#[test]
	fn writes_sorted_entries() {
		let dir = tempfile::tempdir().unwrap();
		let lock = Lock {
			version: 1,
			tools: vec![
				LockedTool::Github(GithubLock {
					api_url: String::new(),
					full_name: "z/repo".to_owned(),
					lane: String::new(),
					requested: Version::parse("1"),
					tag_name: "1".to_owned(),
					assets: Vec::new(),
				}),
				LockedTool::Github(GithubLock {
					api_url: String::new(),
					full_name: "a/repo".to_owned(),
					lane: "cli/".to_owned(),
					requested: Version::parse("1"),
					tag_name: "1".to_owned(),
					assets: Vec::new(),
				}),
				LockedTool::Github(GithubLock {
					api_url: String::new(),
					full_name: "a/repo".to_owned(),
					lane: String::new(),
					requested: Version::parse("2"),
					tag_name: "2".to_owned(),
					assets: Vec::new(),
				}),
			],
		};
		write(&dir.path().join("outpost.lock"), &lock).unwrap();
		let lock = read(&dir.path().join("outpost.lock")).unwrap();
		let order: Vec<Identity> = lock.tools.iter().map(LockedTool::identity).collect();
		assert_eq!(order, vec![
			Identity::Github {
				api_url: String::new(),
				full_name: "a/repo".to_owned(),
				lane: String::new(),
				version: Version::parse("2"),
			},
			Identity::Github {
				api_url: String::new(),
				full_name: "a/repo".to_owned(),
				lane: "cli/".to_owned(),
				version: Version::parse("1"),
			},
			Identity::Github {
				api_url: String::new(),
				full_name: "z/repo".to_owned(),
				lane: String::new(),
				version: Version::parse("1"),
			},
		]);
	}

	#[test]
	fn writes_array_of_tables() {
		let dir = tempfile::tempdir().unwrap();
		let lock = Lock {
			version: 1,
			tools: vec![LockedTool::Github(GithubLock {
				api_url: String::new(),
				full_name: "owner/repo".to_owned(),
				lane: String::new(),
				requested: Version::parse("2.20"),
				tag_name: "2.20".to_owned(),
				assets: vec![_asset(LockTarget::X86_64WindowsMsvc)],
			})],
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
				requested: Version::parse("24"),
				version: "v24.1.0".to_owned(),
				assets: Vec::new(),
			})],
		};
		write(&dir.path().join("outpost.lock"), &lock).unwrap();
		let text = std::fs::read_to_string(dir.path().join("outpost.lock")).unwrap();
		assert!(!text.contains("asset"), "{text}");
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

	#[test]
	fn rejects_invalid_integrity() {
		let dir = tempfile::tempdir().unwrap();
		for integrity in ["0123abcd", "sha512:0123abcd", "sha256:0123abcd"] {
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
			let error = read(&dir.path().join("outpost.lock")).err().unwrap();
			assert!(matches!(&error, LockError::InvalidIntegrity(value) if value == integrity), "{error}");
		}
	}

	#[test]
	fn resolves_empty_integrity_unverified() {
		let dir = tempfile::tempdir().unwrap();
		let text = indoc! {r#"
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
		integrity = ""
		"#};
		std::fs::write(dir.path().join("outpost.lock"), text).unwrap();
		let lock = read(&dir.path().join("outpost.lock")).unwrap();
		let resolution = lock.tools[0].resolution(LockTarget::X86_64LinuxGnu).unwrap();
		assert_eq!((resolution.version(), resolution.checksum()), ("v24.1.0", ""));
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
		assert!(matches!(read(&dir.path().join("outpost.lock")), Err(LockError::MissingTargets(_))));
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
		let error = read(&dir.path().join("outpost.lock")).err().unwrap();
		let duplicate = matches!(error, LockError::DuplicateTarget { target, .. } if target == LockTarget::Aarch64Macos);
		assert!(duplicate, "{error}");
		assert!(error.to_string().contains("target aarch64-macos of 'core:node@24'"), "{error}");
	}

	#[test]
	fn reuses_locked_resolution() {
		let tool = LockedTool::Python(PythonLock {
			variant: PythonVariant::Default,
			x86_64_level: PythonX86_64Level::V1,
			requested: Version::parse("3.14"),
			version: "3.14.1".to_owned(),
			build: "20261124".to_owned(),
			assets: vec![_asset(LockTarget::Aarch64Macos)],
		});
		let expected = ToolResolution::Python(PythonResolution {
			version: "3.14.1".to_owned(),
			build: "20261124".to_owned(),
			url: "https://example.com/tool.tar.gz".to_owned(),
			size: 3,
			format: ArchiveFormat::TarGz,
			sha256: "0".repeat(64),
		});
		assert_eq!(tool.resolution(LockTarget::Aarch64Macos), Some(expected));
		// another target has no asset, so it resolves again
		assert!(tool.resolution(LockTarget::X86_64LinuxGnu).is_none());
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
