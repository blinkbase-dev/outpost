use std::collections::BTreeMap;
use std::env::consts::EXE_SUFFIX;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::{env, fmt, io};

use rayon::ThreadPool;
use regex::regex;
use reqwest::{Client, Response, StatusCode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

use crate::tools::lock::{LockTarget, LockedTool, RustLock};
use crate::tools::tool_spec::RustIdentity;
use crate::tools::version::Version;

pub(crate) struct RustBackend {
	client: RustClient,
}

impl RustBackend {
	pub(crate) fn new(http: Client, options: RustOptions) -> Self {
		Self {
			client: RustClient::new(http, options),
		}
	}

	pub(crate) async fn resolve(&self, identity: &RustIdentity) -> Result<RustLock, RustError> {
		let manifest: RustChannelManifest = toml::from_str(&self.client.manifest(&identity.requested).await?)?;
		let number = manifest
			.pkg
			.rust
			.version
			.split_whitespace()
			.next()
			.ok_or_else(|| RustError::InvalidVersion(manifest.pkg.rust.version.clone()))?;
		let version = if number.ends_with("-nightly") {
			// 1.102.0-nightly locks as nightly-2026-12-07
			format!("nightly-{}", manifest.date)
		} else {
			// 1.100.1 and 1.101.0-beta.5 lock as they are
			number.to_owned()
		};
		Ok(RustLock {
			identity: identity.clone(),
			version,
		})
	}

	pub(crate) async fn install_toolchains(
		&self,
		tools: &[(&LockedTool, &BTreeMap<String, String>)],
		target: LockTarget,
		semaphore: &Semaphore,
		pool: &ThreadPool,
		downloads_dir: &Path,
		tools_dir: &Path,
	) -> Result<Vec<Result<(), RustError>>, RustError> {
		let install_dir = tools_dir.join(install_path());
		if !_rustup_path(&install_dir).exists() {
			self._install_rustup(target, semaphore, pool, downloads_dir, &install_dir).await?;
		}
		let mut installs = Vec::with_capacity(tools.len());
		// one at a time since entries can add components or targets to the same toolchain
		for &(tool, env) in tools {
			let LockedTool::Rust(lock) = tool else {
				unreachable!("only rust entries are installed with rustup");
			};
			let _permit = semaphore.acquire().await.map_err(io::Error::other)?;
			let lock = lock.clone();
			let env = env.clone();
			let install_dir = install_dir.clone();
			let (sender, receiver) = tokio::sync::oneshot::channel();
			pool.spawn(move || {
				let _ = sender.send(_run_toolchain_install(&lock, &env, &install_dir));
			});
			let stopped = || Err(io::Error::other("toolchain install task stopped").into());
			installs.push(receiver.await.unwrap_or_else(|_| stopped()));
		}
		Ok(installs)
	}

	async fn _install_rustup(
		&self,
		target: LockTarget,
		semaphore: &Semaphore,
		pool: &ThreadPool,
		downloads_dir: &Path,
		install_dir: &Path,
	) -> Result<(), RustError> {
		let rustup_init_path = downloads_dir.join(format!("rustup-init{EXE_SUFFIX}"));
		let permit = semaphore.acquire().await.map_err(io::Error::other)?;
		let platform = RustPlatform::from_lock_target(target);
		let release: RustupRelease = toml::from_str(&self.client.rustup_release().await?)?;
		let checksum = self
			.client
			.rustup_init_digest(&release.version, platform.triple)
			.await?
			.split_whitespace()
			.next()
			.unwrap_or_default()
			.to_owned();
		let bytes = self.client.rustup_init(&release.version, platform.triple).await?;
		let digest: String = Sha256::digest(&bytes).iter().map(|byte| format!("{byte:02x}")).collect();
		if !digest.eq_ignore_ascii_case(&checksum) {
			return Err(RustError::ChecksumMismatch { checksum, digest });
		}
		tokio::fs::write(&rustup_init_path, &bytes).await?;
		#[cfg(unix)]
		{
			use std::os::unix::fs::PermissionsExt;
			tokio::fs::set_permissions(&rustup_init_path, std::fs::Permissions::from_mode(0o755)).await?;
		}
		// run the installer on the thread pool without holding a download permit
		drop(permit);
		let install_dir = install_dir.to_path_buf();
		let (sender, receiver) = tokio::sync::oneshot::channel();
		pool.spawn(move || {
			let mut rustup_init = Command::new(&rustup_init_path);
			rustup_init.args(["-y", "--no-modify-path", "--default-toolchain", "none"]);
			let result = _run_rustup(&mut rustup_init, &install_dir);
			let _ = std::fs::remove_file(&rustup_init_path);
			let _ = sender.send(result);
		});
		receiver.await.unwrap_or_else(|_| Err(io::Error::other("rustup-init task stopped").into()))
	}
}

fn _run_toolchain_install(lock: &RustLock, env: &BTreeMap<String, String>, install_dir: &Path) -> Result<(), RustError> {
	let mut command = Command::new(_rustup_path(install_dir));
	command.envs(env);
	command.args(["toolchain", "install", &lock.version, "--profile", lock.identity.profile.as_str()]);
	if !lock.identity.components.is_empty() {
		command.args(["--component", &lock.identity.components.join(",")]);
	}
	if !lock.identity.targets.is_empty() {
		command.args(["--target", &lock.identity.targets.join(",")]);
	}
	_run_rustup(&mut command, install_dir)
}

fn _run_rustup(command: &mut Command, install_dir: &Path) -> Result<(), RustError> {
	// the homes are set last so config env cannot move them out of the install folder
	let output = command
		.envs([("RUSTUP_HOME", install_dir.join("rustup")), ("CARGO_HOME", install_dir.join("cargo"))])
		.output()?;
	if !output.status.success() {
		return Err(RustError::Command {
			status: output.status,
			stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
		});
	}
	Ok(())
}

fn _rustup_path(install_dir: &Path) -> PathBuf {
	install_dir.join(format!("cargo/bin/rustup{EXE_SUFFIX}"))
}

// every toolchain lives in one shared folder that rustup manages
pub(crate) fn install_path() -> PathBuf {
	PathBuf::from("core_rust")
}

pub(crate) fn search_paths() -> Vec<PathBuf> {
	vec![PathBuf::from("cargo/bin")]
}

pub(crate) fn toolchain_installed(install_path: &Path, lock: &RustLock, target: LockTarget) -> bool {
	let triple = RustPlatform::from_lock_target(target).triple;
	let components_path = install_path.join(format!("rustup/toolchains/{}-{triple}/lib/rustlib/components", lock.version));
	let Ok(components) = std::fs::read_to_string(components_path) else {
		return false;
	};
	let profile_components: &[&str] = match lock.identity.profile {
		RustProfile::Default => &["rust-docs", "rustfmt", "clippy"],
		RustProfile::Minimal | RustProfile::Complete => &[],
	};
	// turn clippy-preview-x86_64-pc-windows-msvc back into clippy
	let installed: Vec<&str> = components
		.lines()
		.map(|line| line.strip_suffix(&format!("-{triple}")).unwrap_or(line))
		.map(|line| line.strip_suffix("-preview").unwrap_or(line))
		.collect();
	let components_installed = profile_components
		.iter()
		.copied()
		.chain(lock.identity.components.iter().map(String::as_str))
		.all(|name| installed.contains(&name));
	// the host is skipped because every profile includes its rust-std
	let targets_installed = lock
		.identity
		.targets
		.iter()
		.all(|target| target == triple || installed.contains(&format!("rust-std-{target}").as_str()));
	components_installed && targets_installed
}

// the proxies in cargo/bin pick the toolchain and never install a missing one
pub(crate) fn env(install_dir: &Path, version: &str) -> BTreeMap<String, String> {
	BTreeMap::from([
		("RUSTUP_HOME".to_owned(), install_dir.join("rustup").to_string_lossy().into_owned()),
		("CARGO_HOME".to_owned(), install_dir.join("cargo").to_string_lossy().into_owned()),
		("RUSTUP_TOOLCHAIN".to_owned(), version.to_owned()),
		("RUSTUP_AUTO_INSTALL".to_owned(), "0".to_owned()),
	])
}

// the component sets rustup installs before any extra components
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum RustProfile {
	Minimal,
	#[default]
	Default,
	Complete,
}

impl RustProfile {
	fn as_str(self) -> &'static str {
		match self {
			Self::Minimal => "minimal",
			Self::Default => "default",
			Self::Complete => "complete",
		}
	}
}

// maps the target to the host triple rustup publishes its installer under
struct RustPlatform {
	triple: &'static str,
}

impl RustPlatform {
	fn from_lock_target(target: LockTarget) -> Self {
		let triple = match target {
			LockTarget::X86_64LinuxGnu => "x86_64-unknown-linux-gnu",
			LockTarget::Aarch64LinuxGnu => "aarch64-unknown-linux-gnu",
			LockTarget::X86_64LinuxMusl => "x86_64-unknown-linux-musl",
			LockTarget::Aarch64LinuxMusl => "aarch64-unknown-linux-musl",
			LockTarget::X86_64Macos => "x86_64-apple-darwin",
			LockTarget::Aarch64Macos => "aarch64-apple-darwin",
			LockTarget::X86_64WindowsMsvc => "x86_64-pc-windows-msvc",
			LockTarget::Aarch64WindowsMsvc => "aarch64-pc-windows-msvc",
		};
		Self { triple }
	}
}

#[derive(Clone)]
pub(crate) struct RustOptions {
	dist_url: String,
}

impl RustOptions {
	pub(crate) fn from_process() -> Self {
		let dist_url = env::var("OUTPOST_RUST_DIST_URL")
			.map(|url| url.trim().trim_end_matches('/').to_owned())
			.ok()
			.filter(|url| !url.is_empty());
		match dist_url {
			Some(dist_url) => Self { dist_url },
			None => Self::default(),
		}
	}
}

impl Default for RustOptions {
	fn default() -> Self {
		Self {
			dist_url: "https://static.rust-lang.org".to_owned(),
		}
	}
}

struct RustClient {
	http: Client,
	options: RustOptions,
}

impl RustClient {
	fn manifest_path(requested: &Version) -> Result<String, RustError> {
		match requested {
			Version::Latest => Ok("/dist/channel-rust-stable.toml".to_owned()),
			Version::Prefix(prefix) if matches!(prefix.parts().len(), 2 | 3) => Ok(format!("/dist/channel-rust-{prefix}.toml")),
			Version::Exact(value) => match regex!(r"^(?<channel>stable|beta|nightly)-(?<date>\d{4}-\d{2}-\d{2})$").captures(value) {
				Some(captures) => Ok(format!("/dist/{}/channel-rust-{}.toml", &captures["date"], &captures["channel"])),
				// named channels and releases have their own manifest
				None if regex!(r"^(?:stable|beta|nightly|\d+\.\d+(?:\.\d+)?(?:-beta(?:\.\d+)?)?)$").is_match(value) => Ok(format!("/dist/channel-rust-{value}.toml")),
				None => Err(RustError::NoMatchingVersion(requested.to_string())),
			},
			Version::Prefix(_) => Err(RustError::NoMatchingVersion(requested.to_string())),
		}
	}

	fn rustup_release_path() -> &'static str {
		"/rustup/release-stable.toml"
	}

	fn rustup_init_path(version: &str, triple: &str) -> String {
		format!("/rustup/archive/{version}/{triple}/rustup-init{EXE_SUFFIX}")
	}

	fn new(http: Client, options: RustOptions) -> Self {
		Self { http, options }
	}

	async fn manifest(&self, requested: &Version) -> Result<String, RustError> {
		let path = Self::manifest_path(requested)?;
		match self._get(&path).await {
			// a channel or release without a manifest does not exist
			Err(RustError::Status(StatusCode::NOT_FOUND)) => Err(RustError::NoMatchingVersion(requested.to_string())),
			result => Ok(result?.text().await?),
		}
	}

	async fn rustup_release(&self) -> Result<String, RustError> {
		Ok(self._get(Self::rustup_release_path()).await?.text().await?)
	}

	async fn rustup_init_digest(&self, version: &str, triple: &str) -> Result<String, RustError> {
		let path = format!("{}.sha256", Self::rustup_init_path(version, triple));
		Ok(self._get(&path).await?.text().await?)
	}

	async fn rustup_init(&self, version: &str, triple: &str) -> Result<Vec<u8>, RustError> {
		Ok(self._get(&Self::rustup_init_path(version, triple)).await?.bytes().await?.to_vec())
	}

	async fn _get(&self, path: &str) -> Result<Response, RustError> {
		let url = format!("{}{path}", self.options.dist_url);
		let response = self.http.get(&url).send().await?;
		let status = response.status();
		if !status.is_success() {
			return Err(RustError::Status(status));
		}
		Ok(response)
	}
}

// only the parts of the channel manifest that name the toolchain
#[derive(Deserialize)]
struct RustChannelManifest {
	date: String,
	pkg: RustManifestPackages,
}

#[derive(Deserialize)]
struct RustManifestPackages {
	rust: RustManifestPackage,
}

#[derive(Deserialize)]
struct RustManifestPackage {
	version: String,
}

#[derive(Deserialize)]
struct RustupRelease {
	version: String,
}

#[derive(Debug)]
pub(crate) enum RustError {
	Http(reqwest::Error),
	Parse(toml::de::Error),
	Io(std::io::Error),
	Status(StatusCode),
	NoMatchingVersion(String),
	InvalidVersion(String),
	ChecksumMismatch { checksum: String, digest: String },
	Command { status: ExitStatus, stderr: String },
}

impl From<reqwest::Error> for RustError {
	fn from(error: reqwest::Error) -> Self {
		Self::Http(error)
	}
}

impl From<toml::de::Error> for RustError {
	fn from(error: toml::de::Error) -> Self {
		Self::Parse(error)
	}
}

impl From<std::io::Error> for RustError {
	fn from(error: std::io::Error) -> Self {
		Self::Io(error)
	}
}

impl fmt::Display for RustError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Http(error) => write!(f, "rust request failed: {error}"),
			Self::Parse(error) => write!(f, "rust dist parse failed: {error}"),
			Self::Io(error) => write!(f, "rustup setup failed: {error}"),
			Self::Status(status) => write!(f, "rust dist returned {status}"),
			Self::NoMatchingVersion(version) => write!(f, "no rust toolchain found matching version '{version}'"),
			Self::InvalidVersion(version) => write!(f, "unrecognized rust version '{version}' in channel manifest"),
			Self::ChecksumMismatch { checksum, digest } => write!(f, "sha256 mismatch for rustup-init: expected {checksum}, got {digest}"),
			Self::Command { status, stderr } if stderr.is_empty() => write!(f, "rustup exited with {status}"),
			Self::Command { status, stderr } => write!(f, "rustup exited with {status}: {stderr}"),
		}
	}
}

impl std::error::Error for RustError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		match self {
			Self::Http(error) => Some(error),
			Self::Parse(error) => Some(error),
			Self::Io(error) => Some(error),
			Self::Status(_) => None,
			Self::NoMatchingVersion(_) => None,
			Self::InvalidVersion(_) => None,
			Self::ChecksumMismatch { .. } => None,
			Self::Command { .. } => None,
		}
	}
}
