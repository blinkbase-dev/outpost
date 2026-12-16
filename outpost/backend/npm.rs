use std::collections::{BTreeMap, HashSet};
use std::env::consts::EXE_SUFFIX;
use std::ffi::OsString;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::{fmt, io};

use reqwest::Url;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

use super::github::tag_component;
use crate::tools::lock::{LockTarget, LockedTool, NpmLock, NpmPackage};
use crate::tools::tool_spec::NpmIdentity;
use crate::tools::version::{Version, tag_version};

#[derive(Clone, Copy)]
pub(crate) struct NpmBackend;

impl NpmBackend {
	pub(crate) async fn resolve(&self, identity: &NpmIdentity, node_dir: Option<&Path>, env: &BTreeMap<String, String>) -> Result<NpmLock, NpmError> {
		let identity = identity.clone();
		let node_dir = node_dir.ok_or(NpmError::MissingNode)?.to_path_buf();
		let env = env.clone();
		let task = tokio::task::spawn_blocking(move || _resolve(&identity, &node_dir, &env));
		task.await.unwrap_or_else(|error| Err(io::Error::other(error).into()))
	}

	pub(crate) async fn install_packages(
		&self,
		tools: &[(&LockedTool, Option<PathBuf>, &BTreeMap<String, String>)],
		target: LockTarget,
		semaphore: &Arc<Semaphore>,
		tools_dir: &Path,
		progress: NpmProgressFn,
	) -> Vec<Result<(), NpmError>> {
		let mut handles = Vec::with_capacity(tools.len());
		for (index, (tool, node_dir, env)) in tools.iter().enumerate() {
			let LockedTool::Npm(lock) = tool else {
				unreachable!("only npm entries are installed with npm");
			};
			let permit = Arc::clone(semaphore).acquire_owned().await;
			let lock = lock.clone();
			let node_dir = node_dir.clone();
			let env = (*env).clone();
			let install_dir = tools_dir.join(tool.install_path(target));
			let progress = Arc::clone(&progress);
			handles.push(tokio::task::spawn_blocking(move || {
				let result = match permit {
					Ok(_permit) => _install(&lock, node_dir.as_deref(), &env, &install_dir, target, index, &progress),
					Err(error) => Err(io::Error::other(error).into()),
				};
				progress(NpmProgress {
					index,
					package: String::new(),
					done: 0,
					total: 0,
					finished: true,
				});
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

fn _resolve(identity: &NpmIdentity, node_dir: &Path, env: &BTreeMap<String, String>) -> Result<NpmLock, NpmError> {
	let mut npm = _npm(node_dir, env)?;
	let temp_dir = tempfile::tempdir()?;
	let requested = match &identity.git {
		Some(url) if url.scheme().starts_with("git") => url.to_string(),
		// npm reads a plain https url as a tarball
		Some(url) => format!("git+{url}"),
		// npm reads a bare version as exact
		None => match &identity.requested {
			Version::Exact(value) | Version::Native(value) => value.clone(),
			requested => requested.to_string(),
		},
	};
	let package = json!({ "dependencies": { (identity.name.as_str()): requested } });
	std::fs::write(temp_dir.path().join("package.json"), package.to_string())?;
	npm
		.current_dir(temp_dir.path())
		.arg("install")
		.arg("--save") // overrides save=false in npmrc, which prevents npm from writing the lock
		.arg("--no-global") // overrides global=true in npmrc, global installs cannot have a lock
		.arg("--install-strategy=shallow")
		.arg("--package-lock-only")
		.arg("--ignore-scripts")
		.arg(_allow_git(identity))
		.arg("--no-audit")
		.arg("--no-legacy-peer-deps") // overrides legacy-peer-deps=true in npmrc, which skips required peers
		.arg("--lockfile-version=3")
		.arg("--loglevel=error")
		.arg("--omit-lockfile-registry-resolved")
		.args(["--registry", _default_registry(identity)])
		.arg("--no-update-notifier");
	let output = npm.output()?;
	if !output.status.success() {
		return Err(NpmError::Resolve {
			status: output.status,
			stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
		});
	}
	let lock: NpmPackageLock = serde_json::from_slice(&std::fs::read(temp_dir.path().join("package-lock.json"))?)?;
	if lock.lockfile_version != 3 {
		return Err(NpmError::UnsupportedLockfileVersion(lock.lockfile_version));
	}
	let mut npm_packages = lock.packages;
	// the root entry is the package.json written above
	npm_packages.remove("");
	let version = npm_packages
		.get(&format!("node_modules/{}", identity.name))
		.and_then(|package| package.version.clone())
		.ok_or(NpmError::MissingVersion)?;
	Ok(NpmLock {
		identity: identity.clone(),
		version,
		lockfile_version: lock.lockfile_version,
		npm_packages,
	})
}

fn _install(
	lock: &NpmLock,
	node_dir: Option<&Path>,
	env: &BTreeMap<String, String>,
	install_dir: &Path,
	target: LockTarget,
	index: usize,
	progress: &NpmProgressFn,
) -> Result<(), NpmError> {
	let mut npm = _npm(node_dir.ok_or(NpmError::MissingNode)?, env)?;
	// an existing install_dir counts as installed, so it is only created by the rename at the end
	let temp_dir = install_dir.with_added_extension("tmp");
	if temp_dir.exists() {
		std::fs::remove_dir_all(&temp_dir)?;
	}
	std::fs::create_dir_all(&temp_dir)?;
	// clear the bins of required peers in package-lock.json, otherwise npm adds them to .bin
	let tool_path = format!("node_modules/{}", lock.identity.name);
	let mut npm_packages = lock.npm_packages.clone();
	for (path, package) in &mut npm_packages {
		if *path != tool_path && !path.contains("/node_modules/") {
			// npm adds only the bins of top-level packages to node_modules/.bin
			package.bin.clear();
		}
	}
	// git tools install the locked commit from the resolved url
	let requested = lock
		.npm_packages
		.get(&tool_path)
		.and_then(|package| package.resolved.as_deref())
		.unwrap_or(&lock.version);
	let package = json!({ "dependencies": { (lock.identity.name.as_str()): requested } });
	let package_lock = json!({ "lockfileVersion": lock.lockfile_version, "packages": npm_packages });
	std::fs::write(temp_dir.join("package.json"), package.to_string())?;
	std::fs::write(temp_dir.join("package-lock.json"), package_lock.to_string())?;
	npm
		.current_dir(&temp_dir)
		.arg("ci")
		.arg("--install-strategy=shallow")
		.arg("--include=optional") // overrides omit=optional in npmrc, native binaries are often optional
		.arg("--include=peer") // overrides omit=peer in npmrc, tools can fail without required peers
		.arg(_allow_git(&lock.identity))
		.arg("--no-audit")
		.arg("--bin-links") // overrides bin-links=false in npmrc, which skips node_modules/.bin
		.arg("--no-color") // overrides color=always in npmrc, colored lines cannot be parsed
		.arg("--no-global") // overrides global=true in npmrc
		.arg("--no-legacy-peer-deps") // overrides legacy-peer-deps=true in npmrc, which skips required peers
		.arg("--loglevel=error")
		.args(["--registry", _default_registry(&lock.identity)])
		.arg("--timing") // prints a line for each installed package
		.arg("--no-update-notifier");
	if lock.identity.allow_scripts {
		// npm 12 blocks install scripts without the second flag, older versions ignore it
		npm.args(["--no-ignore-scripts", "--dangerously-allow-all-scripts"]);
	} else {
		npm.arg("--ignore-scripts");
	}
	// npm never reports bundled packages, and newer versions skip packages for other platforms
	let platform = NpmPlatform::from_lock_target(target);
	let mut pending: HashSet<&str> = HashSet::new();
	for (path, package) in &lock.npm_packages {
		if !package.in_bundle && platform.supports(package) {
			pending.insert(path);
		}
	}
	let total = pending.len() as u64;
	let on_package = |package: &str, done: u64| {
		progress(NpmProgress {
			index,
			package: package.to_owned(),
			done,
			total,
			finished: false,
		})
	};
	on_package("", 0);
	let result = _run_npm_ci(&mut npm, |path| {
		if pending.remove(path) {
			// node_modules/eslint/node_modules/@eslint/js is shown as @eslint/js
			let package = path.rsplit("node_modules/").next().unwrap_or(path);
			on_package(package, total - pending.len() as u64);
		}
	});
	if let Err(error) = result {
		let _ = std::fs::remove_dir_all(&temp_dir);
		return Err(error);
	}
	std::fs::rename(&temp_dir, install_dir)?;
	Ok(())
}

fn _run_npm_ci(npm: &mut Command, mut on_package: impl FnMut(&str)) -> Result<(), NpmError> {
	let mut child = npm.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn()?;
	let mut stderr = String::new();
	let read = child.stderr.take().map_or(Ok(()), |pipe| {
		for line in BufReader::new(pipe).split(b'\n') {
			let line = line?;
			let line = String::from_utf8_lossy(&line);
			// timing lines are left out of the error message
			let Some(timing) = line.strip_prefix("npm timing ") else {
				stderr.push_str(&line);
				stderr.push('\n');
				continue;
			};
			// reifyNode:node_modules/eslint Completed in 12ms
			if let Some((path, _)) = timing.strip_prefix("reifyNode:").and_then(|timing| timing.split_once(' ')) {
				on_package(path);
			}
		}
		Ok::<_, io::Error>(())
	});
	// wait for npm to exit even when reading failed
	let status = child.wait()?;
	read?;
	if !status.success() {
		return Err(NpmError::Install {
			status,
			stderr: stderr.trim().to_owned(),
		});
	}
	Ok(())
}

fn _npm(node_dir: &Path, env: &BTreeMap<String, String>) -> Result<Command, NpmError> {
	let (bin_dir, lib_dir) = if cfg!(windows) {
		(node_dir.to_path_buf(), node_dir.to_path_buf())
	} else {
		(node_dir.join("bin"), node_dir.join("lib"))
	};
	let npm_dir = lib_dir.join("node_modules").join("npm");
	let npm_cli = npm_dir.join("bin").join("npm-cli.js");
	if !npm_cli.is_file() {
		return Err(NpmError::MissingNpm(npm_cli));
	}
	let package: Value = serde_json::from_slice(&std::fs::read(npm_dir.join("package.json"))?)?;
	let version = package["version"].as_str().unwrap_or_default();
	// older npm ignores --install-strategy
	if tag_version(version).is_none_or(|version| version.major < 9) {
		return Err(NpmError::UnsupportedNpm(version.to_owned()));
	}
	let mut command = Command::new(bin_dir.join(format!("node{EXE_SUFFIX}")));
	// install scripts look up node in PATH, npm does not add it
	let mut paths = vec![bin_dir];
	// a PATH from the config replaces the inherited one
	if let Some(existing) = env.get("PATH").map(OsString::from).or_else(|| std::env::var_os("PATH")) {
		paths.extend(std::env::split_paths(&existing));
	}
	let path = std::env::join_paths(paths).map_err(io::Error::other)?;
	command.arg(npm_cli).envs(env).env("PATH", path);
	Ok(command)
}

// a git dependency can run code through its own npmrc even with --ignore-scripts
fn _allow_git(identity: &NpmIdentity) -> &str {
	if identity.git.is_some() { "--allow-git=root" } else { "--allow-git=none" }
}

// always passed so the locked registry beats npmrc and env, and the lock has no tarball urls
fn _default_registry(identity: &NpmIdentity) -> &str {
	identity.registry.as_ref().map_or("https://registry.npmjs.org/", Url::as_str)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NpmPackageLock {
	lockfile_version: u32,
	#[serde(default)]
	packages: BTreeMap<String, NpmPackage>, // missing in version 1
}

// dependencies and allow_scripts can differ at the same version so the folder name includes a hash
pub(crate) fn install_path(lock: &NpmLock) -> PathBuf {
	let name = lock.identity.name.trim_start_matches('@').to_ascii_lowercase().replace(['-', '.', '/'], "_");
	let content = serde_json::to_vec(&(lock.identity.allow_scripts, &lock.npm_packages)).expect("npm packages have string keys");
	let digest = Sha256::digest(content);
	let hash: String = digest.iter().take(4).map(|byte| format!("{byte:02x}")).collect();
	PathBuf::from(format!("npm_{name}")).join(format!("{}_{hash}", tag_component(&lock.version)))
}

pub(crate) fn search_paths() -> Vec<PathBuf> {
	vec![PathBuf::from("node_modules").join(".bin")]
}

// maps the target to the os, cpu and libc names npm packages use
struct NpmPlatform {
	os: &'static str,
	cpu: &'static str,
	libc: &'static str,
}

impl NpmPlatform {
	fn from_lock_target(target: LockTarget) -> Self {
		let (os, cpu, libc) = match target {
			LockTarget::X86_64LinuxGnu => ("linux", "x64", "glibc"),
			LockTarget::Aarch64LinuxGnu => ("linux", "arm64", "glibc"),
			LockTarget::X86_64LinuxMusl => ("linux", "x64", "musl"),
			LockTarget::Aarch64LinuxMusl => ("linux", "arm64", "musl"),
			LockTarget::X86_64Macos => ("darwin", "x64", "none"),
			LockTarget::Aarch64Macos => ("darwin", "arm64", "none"),
			LockTarget::X86_64WindowsMsvc => ("win32", "x64", "none"),
			LockTarget::Aarch64WindowsMsvc => ("win32", "arm64", "none"),
		};
		Self { os, cpu, libc }
	}

	fn supports(&self, package: &NpmPackage) -> bool {
		// a list names the supported values, or the unsupported ones as in !win32
		let matches = |list: &[String], value: &str| {
			if list.iter().all(|entry| entry.starts_with('!')) {
				return !list.contains(&format!("!{value}"));
			}
			list.iter().any(|entry| entry == value)
		};
		matches(&package.os, self.os) && matches(&package.cpu, self.cpu) && matches(&package.libc, self.libc)
	}
}

pub(crate) type NpmProgressFn = Arc<dyn Fn(NpmProgress) + Send + Sync>;

pub(crate) struct NpmProgress {
	pub(crate) index: usize,
	pub(crate) package: String, // the last installed package
	pub(crate) done: u64,
	pub(crate) total: u64,
	pub(crate) finished: bool,
}

#[derive(Debug)]
pub(crate) enum NpmError {
	Io(io::Error),
	Parse(serde_json::Error),
	MissingNode,
	MissingNpm(PathBuf),
	UnsupportedNpm(String),
	MissingVersion,
	UnsupportedLockfileVersion(u32),
	Resolve { status: ExitStatus, stderr: String },
	Install { status: ExitStatus, stderr: String },
}

impl From<io::Error> for NpmError {
	fn from(error: io::Error) -> Self {
		Self::Io(error)
	}
}

impl From<serde_json::Error> for NpmError {
	fn from(error: serde_json::Error) -> Self {
		Self::Parse(error)
	}
}

impl fmt::Display for NpmError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Io(error) => write!(f, "npm io failed:\n{error}"),
			Self::Parse(error) => write!(f, "npm json failed:\n{error}"),
			Self::MissingNode => write!(f, "npm tools need node, add 'core:node' to the config"),
			Self::MissingNpm(path) => write!(f, "npm not found at '{}'", path.display()),
			Self::UnsupportedNpm(version) => write!(f, "unsupported npm version '{version}', expected 9 or newer, update 'core:node'"),
			Self::MissingVersion => write!(f, "package-lock.json has no version for this package"),
			Self::UnsupportedLockfileVersion(version) => write!(f, "unsupported package-lock.json version {version}, expected 3"),
			Self::Resolve { status, stderr } if stderr.is_empty() => write!(f, "npm install --package-lock-only failed with {status}"),
			Self::Resolve { status, stderr } => write!(f, "npm install --package-lock-only failed with {status}:\n{stderr}"),
			Self::Install { status, stderr } if stderr.is_empty() => write!(f, "npm ci failed with {status}"),
			Self::Install { status, stderr } => write!(f, "npm ci failed with {status}:\n{stderr}"),
		}
	}
}

impl std::error::Error for NpmError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		match self {
			Self::Io(error) => Some(error),
			Self::Parse(error) => Some(error),
			Self::MissingNode => None,
			Self::MissingNpm(_) => None,
			Self::UnsupportedNpm(_) => None,
			Self::MissingVersion => None,
			Self::UnsupportedLockfileVersion(_) => None,
			Self::Resolve { .. } => None,
			Self::Install { .. } => None,
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn skips_packages_for_other_platforms() {
		#[rustfmt::skip]
		let cases = [
			(json!({ "os": "linux" }), LockTarget::X86_64LinuxGnu, LockTarget::X86_64Macos),
			(json!({ "os": ["!win32"] }), LockTarget::X86_64Macos, LockTarget::X86_64WindowsMsvc),
			(json!({ "os": ["darwin"], "cpu": ["arm64"] }), LockTarget::Aarch64Macos, LockTarget::X86_64Macos),
			(json!({ "cpu": ["x64"], "libc": ["glibc"] }), LockTarget::X86_64LinuxGnu, LockTarget::X86_64LinuxMusl),
			(json!({ "cpu": ["arm64"], "libc": ["musl"] }), LockTarget::Aarch64LinuxMusl, LockTarget::Aarch64LinuxGnu),
		];
		for (package, supported, unsupported) in cases {
			let npm_package: NpmPackage = serde_json::from_value(package.clone()).unwrap();
			assert!(NpmPlatform::from_lock_target(supported).supports(&npm_package), "{package}");
			assert!(!NpmPlatform::from_lock_target(unsupported).supports(&npm_package), "{package}");
		}
	}
}
