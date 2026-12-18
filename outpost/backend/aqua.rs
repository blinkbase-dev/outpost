use std::collections::{BTreeMap, BTreeSet};
use std::env::consts::EXE_SUFFIX;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::{Arc, Mutex, PoisonError};
use std::{fmt, io};

use serde::Deserialize;
use serde_json::json;
use tokio::sync::Semaphore;

use super::github::tag_component;
use crate::tools::lock::{AquaAsset, AquaLock, LockTarget, LockedTool};
use crate::tools::tool_spec::AquaIdentity;
use crate::tools::version::Version;

// aqua's platforms and their lock targets, linux assets go to the gnu targets only
const AQUA_PLATFORMS: [(&str, &str, LockTarget); 6] = [
	("linux", "amd64", LockTarget::X86_64LinuxGnu),
	("linux", "arm64", LockTarget::Aarch64LinuxGnu),
	("darwin", "amd64", LockTarget::X86_64Macos),
	("darwin", "arm64", LockTarget::Aarch64Macos),
	("windows", "amd64", LockTarget::X86_64WindowsMsvc),
	("windows", "arm64", LockTarget::Aarch64WindowsMsvc),
];

#[derive(Clone)]
pub(crate) struct AquaBackend {
	root_dir: PathBuf,
	resolving: Arc<Mutex<()>>, // resolves share the registry cache in root_dir so they go one at a time
}

impl AquaBackend {
	pub(crate) fn new(tools_dir: &Path) -> Self {
		Self {
			root_dir: tools_dir.join("core_aqua"),
			resolving: Arc::new(Mutex::new(())),
		}
	}

	pub(crate) async fn resolve(&self, identity: &AquaIdentity, aqua_dir: Option<&Path>, env: &BTreeMap<String, String>) -> Result<AquaLock, AquaError> {
		let identity = identity.clone();
		let aqua_dir = aqua_dir.ok_or(AquaError::MissingAqua)?.to_path_buf();
		let env = env.clone();
		let backend = self.clone();
		let task = tokio::task::spawn_blocking(move || {
			let _resolving = backend.resolving.lock().unwrap_or_else(PoisonError::into_inner);
			_resolve(&identity, &aqua_dir, &backend.root_dir, &env)
		});
		task.await.unwrap_or_else(|error| Err(io::Error::other(error).into()))
	}

	pub(crate) async fn install_packages(
		&self,
		tools: &[(&LockedTool, Option<PathBuf>, &BTreeMap<String, String>)],
		target: LockTarget,
		semaphore: &Arc<Semaphore>,
		tools_dir: &Path,
		progress: AquaProgressFn,
	) -> Vec<Result<(), AquaError>> {
		let mut handles = Vec::with_capacity(tools.len());
		for (index, (tool, aqua_dir, env)) in tools.iter().enumerate() {
			let LockedTool::Aqua(lock) = tool else {
				unreachable!("only aqua entries are installed with aqua");
			};
			let permit = Arc::clone(semaphore).acquire_owned().await;
			let lock = lock.clone();
			let aqua_dir = aqua_dir.clone();
			let root_dir = self.root_dir.clone();
			let env = (*env).clone();
			let install_dir = tools_dir.join(tool.install_path(target));
			let progress = Arc::clone(&progress);
			handles.push(tokio::task::spawn_blocking(move || {
				progress(AquaProgress { index, finished: false });
				let result = match permit {
					Ok(_permit) => _install(&lock, aqua_dir.as_deref(), &root_dir, &env, &install_dir, target),
					Err(error) => Err(io::Error::other(error).into()),
				};
				progress(AquaProgress { index, finished: true });
				result
			}));
		}
		// results keep spawn order so they zip with the tools
		let mut results = Vec::with_capacity(handles.len());
		for handle in handles {
			results.push(handle.await.unwrap_or_else(|error| Err(io::Error::other(error).into())));
		}
		results
	}
}

fn _resolve(identity: &AquaIdentity, aqua_dir: &Path, root_dir: &Path, env: &BTreeMap<String, String>) -> Result<AquaLock, AquaError> {
	let temp_dir = tempfile::tempdir()?;
	let aqua = Aqua::new(aqua_dir, root_dir, env, temp_dir.path())?;
	let registry_ref = aqua.init()?;
	let version = match &identity.requested {
		Version::Exact(version) => version.clone(),
		_ => aqua.generate(&identity.name)?,
	};
	aqua.write_config(&registry_ref, &identity.name, &version)?;
	let integrities = _integrities(aqua.update_checksum()?)?;
	let registry_id = _registry_id(&registry_ref);
	let registry_json = root_dir.join(format!("{registry_id}.json"));
	let registry_integrity = integrities.get(&registry_id).cloned().ok_or(AquaError::MissingChecksum(registry_id))?;
	let binary_names = _binary_names(&std::fs::read(registry_json)?, &identity.name)?;
	let pkgs = root_dir.join("pkgs");
	// an asset shared by platforms can hold different paths per platform
	let mut targets: BTreeMap<(&String, BTreeMap<String, String>), Vec<LockTarget>> = BTreeMap::new();
	for (goos, goarch, target) in AQUA_PLATFORMS {
		let mut asset_id = None;
		let mut binaries = BTreeMap::new();
		for name in &binary_names {
			let Some(path) = aqua.which(goos, goarch, name)? else {
				continue;
			};
			// 'aqua which' also searches PATH, so keep only paths under pkgs/<checksum id>
			let Some((id, binary)) = integrities.keys().find_map(|id| Some((id, path.strip_prefix(pkgs.join(id)).ok()?))) else {
				continue;
			};
			asset_id = Some(id);
			binaries.insert(name.clone(), binary.to_string_lossy().replace('\\', "/"));
		}
		if let Some(id) = asset_id {
			targets.entry((id, binaries)).or_default().push(target);
		}
	}
	if targets.is_empty() {
		return Err(AquaError::NoBinaries);
	}
	let assets = targets
		.into_iter()
		.map(|((id, binaries), targets)| AquaAsset {
			targets,
			id: id.clone(),
			integrity: integrities[id].clone(),
			binaries,
		})
		.collect();
	Ok(AquaLock {
		identity: identity.clone(),
		version,
		registry: registry_ref,
		registry_integrity,
		assets,
	})
}

fn _integrities(checksums: Vec<AquaChecksum>) -> Result<BTreeMap<String, String>, AquaError> {
	let mut integrities = BTreeMap::new();
	for checksum in checksums {
		if !matches!(checksum.algorithm.as_str(), "sha256" | "sha512") {
			return Err(AquaError::UnsupportedChecksum(checksum.algorithm));
		}
		integrities.insert(checksum.id, format!("{}:{}", checksum.algorithm, checksum.checksum.to_ascii_lowercase()));
	}
	Ok(integrities)
}

fn _registry_id(registry_ref: &str) -> String {
	format!("registries/github_content/github.com/aquaproj/aqua-registry/{registry_ref}/registry.yaml")
}

fn _binary_names(registry: &[u8], name: &str) -> Result<BTreeSet<String>, AquaError> {
	let registry: AquaRegistry = serde_json::from_slice(registry)?;
	let package = registry
		.packages
		.iter()
		// a package without a name is named after its repository
		.find(|package| match (&package.name, &package.repo_owner, &package.repo_name) {
			(Some(package_name), _, _) => package_name == name,
			(None, Some(owner), Some(repo)) => name == format!("{owner}/{repo}"),
			_ => false,
		})
		.ok_or_else(|| AquaError::PackageNotFound(name.to_owned()))?;
	// build types compile from source and have no checksum to lock
	if matches!(package.kind.as_str(), "go_install" | "go_build" | "cargo") {
		return Err(AquaError::UnsupportedType(package.kind.clone()));
	}
	// files can sit at the top, in version_overrides and in overrides
	let versions = &package.version_overrides;
	let overrides = package.overrides.iter().chain(versions.iter().flat_map(|version| &version.overrides));
	let files = package
		.files
		.iter()
		.chain(versions.iter().flat_map(|version| &version.files))
		.chain(overrides.flat_map(|over| &over.files));
	let mut binary_names: BTreeSet<String> = files.map(|file| file.name.clone()).collect();
	if package.files.is_empty() {
		binary_names.insert(name.rsplit_once('/').map_or(name, |(_, last)| last).to_owned());
	}
	Ok(binary_names)
}

fn _install(
	lock: &AquaLock,
	aqua_dir: Option<&Path>,
	root_dir: &Path,
	env: &BTreeMap<String, String>,
	install_dir: &Path,
	target: LockTarget,
) -> Result<(), AquaError> {
	let aqua_dir = aqua_dir.ok_or(AquaError::MissingAqua)?;
	let asset = lock
		.assets
		.iter()
		.find(|asset| asset.targets.contains(&target))
		.ok_or(AquaError::NoAsset(target))?;
	// aqua skips the download and its checksum check when the package folder exists
	let package_dir = root_dir.join("pkgs").join(&asset.id);
	if package_dir.exists() {
		std::fs::remove_dir_all(&package_dir)?;
	}
	let temp_dir = tempfile::tempdir()?;
	let aqua = Aqua::new(aqua_dir, root_dir, env, temp_dir.path())?;
	aqua.write_config(&lock.registry, &lock.identity.name, &lock.version)?;
	let registry_id = _registry_id(&lock.registry);
	let checksums: Vec<_> = [(&asset.id, &asset.integrity), (&registry_id, &lock.registry_integrity)]
		.into_iter()
		.map(|(id, integrity)| {
			let (algorithm, checksum) = integrity.split_once(':').unwrap_or_default();
			json!({ "id": id, "checksum": checksum, "algorithm": algorithm })
		})
		.collect();
	std::fs::write(temp_dir.path().join("aqua-checksums.json"), json!({ "checksums": checksums }).to_string())?;
	aqua.install()?;
	if let Some(parent) = install_dir.parent() {
		std::fs::create_dir_all(parent)?;
	}
	std::fs::rename(&package_dir, install_dir)?;
	Ok(())
}

pub(crate) fn install_path(name: &str, version: &str) -> PathBuf {
	let name = name.to_ascii_lowercase().replace(['.', '/', '-', '~'], "_");
	PathBuf::from(format!("aqua_{name}")).join(tag_component(version))
}

struct Aqua<'a> {
	path: PathBuf,
	root_dir: &'a Path,
	env: &'a BTreeMap<String, String>,
	config_dir: &'a Path,
	config: PathBuf,
}

impl<'a> Aqua<'a> {
	fn new(aqua_dir: &Path, root_dir: &'a Path, env: &'a BTreeMap<String, String>, config_dir: &'a Path) -> Result<Self, AquaError> {
		let path = aqua_dir.join(format!("aqua{EXE_SUFFIX}"));
		if !path.is_file() {
			return Err(AquaError::MissingAquaExecutable(path));
		}
		Ok(Self {
			path,
			root_dir,
			env,
			config_dir,
			config: config_dir.join("aqua.yaml"),
		})
	}

	// writes the latest registry ref into the config and returns it
	fn init(&self) -> Result<String, AquaError> {
		Self::_output(self._command().args(["init", "aqua.yaml"]))?;
		std::fs::read_to_string(&self.config)?
			.lines()
			.find_map(|line| line.trim().strip_prefix("ref:")?.split_whitespace().next().map(str::to_owned))
			.ok_or(AquaError::MissingRef)
	}

	// json is valid yaml, so the config is written as json
	fn write_config(&self, registry_ref: &str, name: &str, version: &str) -> Result<(), AquaError> {
		let config = json!({
			"checksum": { "enabled": true, "require_checksum": true },
			"registries": [{ "type": "standard", "ref": registry_ref }],
			"packages": [{ "name": format!("{name}@{version}") }],
		});
		std::fs::write(&self.config, config.to_string())?;
		Ok(())
	}

	fn generate(&self, name: &str) -> Result<String, AquaError> {
		let output = Self::_output(self._command().args(["generate", name]))?;
		let prefix = format!("- name: {name}@");
		output
			.lines()
			.find_map(|line| line.trim().strip_prefix(&prefix).map(str::to_owned))
			.ok_or_else(|| AquaError::MissingVersion(name.to_owned()))
	}

	fn update_checksum(&self) -> Result<Vec<AquaChecksum>, AquaError> {
		Self::_output(self._command().arg("update-checksum"))?;
		let checksums: AquaChecksums = serde_json::from_slice(&std::fs::read(self.config_dir.join("aqua-checksums.json"))?)?;
		Ok(checksums.checksums)
	}

	fn install(&self) -> Result<(), AquaError> {
		Self::_output(self._command().arg("install"))?;
		Ok(())
	}

	fn which(&self, goos: &str, goarch: &str, command: &str) -> Result<Option<PathBuf>, AquaError> {
		let output = Self::_output(self._command().env("AQUA_GOOS", goos).env("AQUA_GOARCH", goarch).args(["which", command]));
		match output {
			Ok(path) => Ok(Some(PathBuf::from(path.trim()))),
			Err(AquaError::Aqua { stderr, .. }) if stderr.contains("command is not found") => Ok(None),
			Err(error) => Err(error),
		}
	}

	fn _command(&self) -> Command {
		let mut aqua = Command::new(&self.path);
		aqua
			.envs(self.env)
			.env("AQUA_ROOT_DIR", self.root_dir)
			.env_remove("AQUA_GLOBAL_CONFIG")
			.current_dir(self.config_dir)
			.args(["--log-level", "error"])
			.args(["--disable-cosign", "--disable-slsa", "--disable-github-artifact-attestation"])
			.args(["-c", "aqua.yaml"]);
		aqua
	}

	fn _output(aqua: &mut Command) -> Result<String, AquaError> {
		let output = aqua.output()?;
		if !output.status.success() {
			return Err(AquaError::Aqua {
				status: output.status,
				stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
			});
		}
		Ok(String::from_utf8_lossy(&output.stdout).into_owned())
	}
}

#[derive(Deserialize)]
struct AquaChecksums {
	checksums: Vec<AquaChecksum>,
}

#[derive(Deserialize)]
struct AquaChecksum {
	id: String,
	checksum: String,
	algorithm: String,
}

#[derive(Deserialize)]
struct AquaRegistry {
	packages: Vec<AquaPackage>,
}

#[derive(Deserialize)]
struct AquaPackage {
	#[serde(rename = "type")]
	kind: String,
	name: Option<String>,
	repo_owner: Option<String>,
	repo_name: Option<String>,
	#[serde(default)]
	files: Vec<AquaFile>,
	#[serde(default)]
	overrides: Vec<AquaOverride>,
	#[serde(default)]
	version_overrides: Vec<AquaVersionOverride>,
}

#[derive(Deserialize)]
struct AquaVersionOverride {
	#[serde(default)]
	files: Vec<AquaFile>,
	#[serde(default)]
	overrides: Vec<AquaOverride>,
}

#[derive(Deserialize)]
struct AquaOverride {
	#[serde(default)]
	files: Vec<AquaFile>,
}

#[derive(Deserialize)]
struct AquaFile {
	name: String,
}

pub(crate) type AquaProgressFn = Arc<dyn Fn(AquaProgress) + Send + Sync>;

pub(crate) struct AquaProgress {
	pub(crate) index: usize,
	pub(crate) finished: bool,
}

#[derive(Debug)]
pub(crate) enum AquaError {
	Io(io::Error),
	Parse(serde_json::Error),
	MissingAqua,
	MissingAquaExecutable(PathBuf),
	MissingRef,
	MissingVersion(String),
	UnsupportedChecksum(String),
	MissingChecksum(String),
	PackageNotFound(String),
	UnsupportedType(String),
	NoBinaries,
	NoAsset(LockTarget),
	Aqua { status: ExitStatus, stderr: String },
}

impl From<io::Error> for AquaError {
	fn from(error: io::Error) -> Self {
		Self::Io(error)
	}
}

impl From<serde_json::Error> for AquaError {
	fn from(error: serde_json::Error) -> Self {
		Self::Parse(error)
	}
}

impl fmt::Display for AquaError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Io(error) => write!(f, "aqua io failed:\n{error}"),
			Self::Parse(error) => write!(f, "aqua json failed:\n{error}"),
			Self::MissingAqua => write!(f, "aqua tools need aqua, add 'github:aquaproj/aqua' to the config"),
			Self::MissingAquaExecutable(path) => write!(f, "aqua not found at '{}'", path.display()),
			Self::MissingRef => write!(f, "aqua init wrote no registry ref"),
			Self::MissingVersion(name) => write!(f, "aqua found no latest version of '{name}', set an exact version such as '=1.2.3'"),
			Self::UnsupportedChecksum(algorithm) => write!(f, "unsupported checksum algorithm '{algorithm}', expected sha256 or sha512"),
			Self::MissingChecksum(id) => write!(f, "aqua-checksums.json has no checksum for '{id}'"),
			Self::PackageNotFound(name) => write!(f, "package '{name}' not found in the aqua registry"),
			Self::UnsupportedType(kind) => write!(f, "aqua package type '{kind}' builds from source and is not supported"),
			Self::NoBinaries => write!(f, "aqua found no binaries for this package"),
			Self::NoAsset(target) => write!(f, "no aqua asset locked for {target}"),
			Self::Aqua { status, stderr } if stderr.is_empty() => write!(f, "aqua failed with {status}"),
			Self::Aqua { status, stderr } => write!(f, "aqua failed with {status}:\n{stderr}"),
		}
	}
}

impl std::error::Error for AquaError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		match self {
			Self::Io(error) => Some(error),
			Self::Parse(error) => Some(error),
			Self::MissingAqua => None,
			Self::MissingAquaExecutable(_) => None,
			Self::MissingRef => None,
			Self::MissingVersion(_) => None,
			Self::UnsupportedChecksum(_) => None,
			Self::MissingChecksum(_) => None,
			Self::PackageNotFound(_) => None,
			Self::UnsupportedType(_) => None,
			Self::NoBinaries => None,
			Self::NoAsset(_) => None,
			Self::Aqua { .. } => None,
		}
	}
}
