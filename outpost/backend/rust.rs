use std::collections::BTreeMap;
use std::env::consts::EXE_SUFFIX;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Instant;
use std::{env, fmt, io};

use rayon::ThreadPool;
use regex::regex;
use reqwest::{Client, Response, StatusCode, Url};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::sync::Semaphore;

use crate::tools::archive::PROGRESS_INTERVAL;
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

	#[allow(clippy::too_many_arguments)]
	pub(crate) async fn install_toolchains(
		&self,
		tools: &[(&LockedTool, &BTreeMap<String, String>)],
		target: LockTarget,
		semaphore: &Semaphore,
		pool: &ThreadPool,
		downloads_dir: &Path,
		tools_dir: &Path,
		progress: RustProgressFn,
	) -> Vec<Result<(), RustError>> {
		let install_dir = tools_dir.join(install_path());
		let finish = |index| {
			progress(RustProgress {
				index,
				stage: RustStage::Install,
				component: None,
				done: 0,
				total: 0,
				finished: true,
			})
		};
		// installing rustup reports on the first row
		if !_rustup_path(&install_dir).exists() {
			let installed = self._install_rustup(target, semaphore, pool, downloads_dir, &install_dir, &progress).await;
			if let Err(error) = installed {
				// every tool fails with the same error since no toolchain installs without rustup
				let error = Arc::new(error);
				(0..tools.len()).for_each(finish);
				return tools.iter().map(|_| Err(RustError::RustupInstall(Arc::clone(&error)))).collect();
			}
		}
		let mut installs = Vec::with_capacity(tools.len());
		// one at a time since entries can add components or targets to the same toolchain
		for (index, &(tool, env)) in tools.iter().enumerate() {
			let LockedTool::Rust(lock) = tool else {
				unreachable!("only rust entries are installed with rustup");
			};
			let _permit = match semaphore.acquire().await {
				Ok(permit) => permit,
				Err(error) => {
					installs.push(Err(io::Error::other(error).into()));
					finish(index);
					continue;
				}
			};
			let lock = lock.clone();
			let env = env.clone();
			let install_dir = install_dir.clone();
			let progress = Arc::clone(&progress);
			let (sender, receiver) = tokio::sync::oneshot::channel();
			pool.spawn(move || {
				let _ = sender.send(_run_toolchain_install(&lock, &env, &install_dir, index, &progress));
			});
			let stopped = || Err(io::Error::other("toolchain install task stopped").into());
			installs.push(receiver.await.unwrap_or_else(|_| stopped()));
			finish(index);
		}
		installs
	}

	async fn _install_rustup(
		&self,
		target: LockTarget,
		semaphore: &Semaphore,
		pool: &ThreadPool,
		downloads_dir: &Path,
		install_dir: &Path,
		progress: &RustProgressFn,
	) -> Result<(), RustError> {
		let rustup_init_path = downloads_dir.join(format!("rustup-init{EXE_SUFFIX}"));
		let permit = semaphore.acquire().await.map_err(io::Error::other)?;
		_download_rustup_init(&self.client, target, &rustup_init_path, progress).await?;
		// install on the thread pool without holding a download permit
		drop(permit);
		let install_dir = install_dir.to_path_buf();
		let progress = Arc::clone(progress);
		let (sender, receiver) = tokio::sync::oneshot::channel();
		pool.spawn(move || {
			let _ = sender.send(_install_rustup_init(&rustup_init_path, &install_dir, &progress));
		});
		receiver.await.unwrap_or_else(|_| Err(io::Error::other("rustup-init task stopped").into()))
	}
}

async fn _download_rustup_init(client: &RustClient, target: LockTarget, path: &Path, progress: &RustProgressFn) -> Result<(), RustError> {
	let on_download = |done: u64, total: u64| {
		progress(RustProgress {
			index: 0,
			stage: RustStage::Download,
			component: Some("rustup".to_owned()),
			done,
			total,
			finished: false,
		})
	};
	// report before fetching the release so the row shows while waiting for the responses
	on_download(0, 0);
	let platform = RustPlatform::from_lock_target(target);
	let release: RustupRelease = toml::from_str(&client.rustup_release().await?)?;
	let checksum = client
		.rustup_init_digest(&release.version, platform.triple)
		.await?
		.split_whitespace()
		.next()
		.unwrap_or_default()
		.to_owned();
	let mut response = client.rustup_init(&release.version, platform.triple).await?;
	let total = response.content_length().unwrap_or(0);
	// report again so the speed counts from the response
	on_download(0, total);
	let mut file = tokio::fs::File::create(path).await?;
	let mut hasher = Sha256::new();
	let (mut written, mut last) = (0u64, Instant::now());
	while let Some(chunk) = response.chunk().await? {
		written += chunk.len() as u64;
		file.write_all(&chunk).await?;
		hasher.update(&chunk);
		if last.elapsed() >= PROGRESS_INTERVAL {
			on_download(written, total);
			last = Instant::now();
		}
	}
	file.flush().await?;
	drop(file);
	on_download(written, total);
	let digest: String = hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect();
	if !digest.eq_ignore_ascii_case(&checksum) {
		let _ = tokio::fs::remove_file(path).await;
		return Err(RustError::ChecksumMismatch { checksum, digest });
	}
	Ok(())
}

fn _install_rustup_init(path: &Path, install_dir: &Path, progress: &RustProgressFn) -> Result<(), RustError> {
	let on_install = |finished: bool| {
		progress(RustProgress {
			index: 0,
			stage: RustStage::Install,
			component: Some("rustup".to_owned()),
			done: 0,
			total: 0,
			finished,
		})
	};
	on_install(false);
	#[cfg(unix)]
	{
		use std::os::unix::fs::PermissionsExt;
		std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
	}
	let mut rustup_init = Command::new(path);
	rustup_init.args(["-y", "--no-modify-path", "--default-toolchain", "none"]);
	let result = _run_rustup(&mut rustup_init, install_dir, |_| {});
	let _ = std::fs::remove_file(path);
	on_install(true);
	result
}

fn _run_toolchain_install(
	lock: &RustLock,
	env: &BTreeMap<String, String>,
	install_dir: &Path,
	index: usize,
	progress: &RustProgressFn,
) -> Result<(), RustError> {
	// report before rustup syncs the channel so the row shows while no component is known yet
	progress(RustProgress {
		index,
		stage: RustStage::Download,
		component: None,
		done: 0,
		total: 0,
		finished: false,
	});
	let mut command = Command::new(_rustup_path(install_dir));
	command.envs(env);
	command.env("RUSTUP_TERM_PROGRESS_WHEN", "always"); // rustup draws its progress bars only on a terminal unless forced
	command.args(["toolchain", "install", &lock.version, "--profile", lock.identity.profile.as_str()]);
	if !lock.identity.components.is_empty() {
		command.args(["--component", &lock.identity.components.join(",")]);
	}
	if !lock.identity.targets.is_empty() {
		command.args(["--target", &lock.identity.targets.join(",")]);
	}
	// rustup redraws every bar on each frame so only changed ones are sent, and the bytes in a bar's
	// current cell are estimated from rustup's rate since it last moved
	let mut last_event = BTreeMap::new();
	let mut last_move = BTreeMap::new();
	_run_rustup(&mut command, install_dir, |frame| {
		let now = Instant::now();
		for (mut event, rate) in _parse_rustup_frame(index, frame) {
			// a queued bar shows 0 B, so the size changing to the full one means its download started
			let moved = last_move.entry(event.component.clone()).or_insert((event.stage, event.done, event.total, now));
			if (moved.0, moved.1, moved.2) != (event.stage, event.done, event.total) {
				*moved = (event.stage, event.done, event.total, now);
			}
			let estimated = (rate as f64 * now.duration_since(moved.3).as_secs_f64()) as u64;
			event.done += estimated.min(event.total / 15);
			if last_event.get(&event.component) != Some(&event) {
				last_event.insert(event.component.clone(), event.clone());
				progress(event);
			}
		}
	})
}

fn _run_rustup(command: &mut Command, install_dir: &Path, mut on_frame: impl FnMut(&str)) -> Result<(), RustError> {
	// the homes are set last so config env cannot move them out of the install folder
	let mut child = command
		.envs([("RUSTUP_HOME", install_dir.join("rustup")), ("CARGO_HOME", install_dir.join("cargo"))])
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.spawn()?;
	// stderr is kept for the error message and drained alongside stdout so neither pipe fills up
	let (stdout, stderr) = std::thread::scope(|scope| {
		let stderr = child.stderr.take().map(|pipe| scope.spawn(move || io::read_to_string(pipe)));
		let stdout = child.stdout.take().map_or(Ok(()), |pipe| {
			for frame in BufReader::new(pipe).split(b'\r') {
				on_frame(String::from_utf8_lossy(&frame?).trim());
			}
			Ok::<_, io::Error>(())
		});
		let stderr = stderr.map(|thread| thread.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)));
		(stdout, stderr)
	});
	// wait for rustup to exit even when reading failed
	let status = child.wait()?;
	stdout?;
	let stderr = stderr.transpose()?.unwrap_or_default();
	if !status.success() {
		return Err(RustError::Command {
			status,
			stderr: stderr.trim().to_owned(),
		});
	}
	Ok(())
}

fn _parse_rustup_frame(index: usize, frame: &str) -> Vec<(RustProgress, u64)> {
	let pattern = regex!(
		r"(?x)
		(?<component>\S+)\s+
		(?<state>downloading|pending\sinstallation|unpacking|installing|installed)\s+
		(?:\[(?<bar>[^\]]*)\]\s+)?
		(?:[-/\\|]\s+)?
		(?<size>[\d.]+\s\w*B)
		(?:\s+\((?<rate>[\d.]+\s\w*B)/s)?"
	);
	frame
		.lines()
		.flat_map(|line| pattern.captures_iter(line))
		.filter_map(|captures| {
			// the bar has 15 cells and the last filled one is the cell in progress
			let filled = captures.name("bar").map_or(0, |bar| bar.as_str().matches('#').count() as u64);
			let total = _parse_size(&captures["size"])?;
			let done = filled.saturating_sub(1) * total / 15;
			let rate = captures.name("rate").and_then(|rate| _parse_size(rate.as_str())).unwrap_or(0);
			let (stage, done, finished) = match &captures["state"] {
				"downloading" => (RustStage::Download, done, false),
				// a downloaded component awaiting the installer is queued until unpacking begins
				"pending installation" => (RustStage::Download, total, false),
				"unpacking" => (RustStage::Extract, done, false),
				"installing" => (RustStage::Install, total, false),
				_ => (RustStage::Install, total, true),
			};
			let event = RustProgress {
				index,
				stage,
				component: Some(captures["component"].to_owned()),
				done,
				total,
				finished,
			};
			Some((event, rate))
		})
		.collect()
}

fn _parse_size(size: &str) -> Option<u64> {
	let (number, unit) = size.split_once(' ')?;
	let scale: u64 = match unit {
		"B" => 1,
		"KiB" => 1 << 10,
		"MiB" => 1 << 20,
		"GiB" => 1 << 30,
		"TiB" => 1 << 40,
		_ => return None,
	};
	Some((number.parse::<f64>().ok()? * scale as f64) as u64)
}

fn _rustup_path(install_dir: &Path) -> PathBuf {
	install_dir.join("cargo").join("bin").join(format!("rustup{EXE_SUFFIX}"))
}

// every toolchain lives in one shared folder that rustup manages
pub(crate) fn install_path() -> PathBuf {
	PathBuf::from("core_rust")
}

pub(crate) fn search_paths() -> Vec<PathBuf> {
	vec![PathBuf::from("cargo").join("bin")]
}

pub(crate) fn toolchain_installed(install_path: &Path, lock: &RustLock, target: LockTarget) -> bool {
	let triple = RustPlatform::from_lock_target(target).triple;
	let toolchain_path = install_path.join("rustup").join("toolchains").join(format!("{}-{triple}", lock.version));
	let components_path = toolchain_path.join("lib").join("rustlib").join("components");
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
		.map(|name| name.strip_suffix("-preview").unwrap_or(name)) // requests may name either llvm-tools or llvm-tools-preview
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
	dist_url: Url,
}

impl RustOptions {
	pub(crate) fn from_process() -> Result<Self, RustError> {
		let key = "OUTPOST_RUST_DIST_URL";
		let Some(url) = env::var(key).ok().filter(|url| !url.trim().is_empty()) else {
			return Ok(Self::default());
		};
		let dist_url = Url::parse(&url)
			.ok()
			.filter(|url| !url.cannot_be_a_base())
			.ok_or(RustError::InvalidUrl { key, url })?;
		Ok(Self { dist_url })
	}
}

impl Default for RustOptions {
	fn default() -> Self {
		Self {
			dist_url: Url::parse("https://static.rust-lang.org").expect("default url is valid"),
		}
	}
}

struct RustClient {
	http: Client,
	options: RustOptions,
}

impl RustClient {
	fn new(http: Client, options: RustOptions) -> Self {
		Self { http, options }
	}

	fn manifest_url(&self, requested: &Version) -> Result<Url, RustError> {
		let (date, channel) = match requested {
			Version::Latest => (None, "stable".to_owned()),
			Version::Prefix(prefix) if matches!(prefix.parts().len(), 2 | 3) => (None, prefix.to_string()),
			Version::Exact(value) => match regex!(r"^(?<channel>stable|beta|nightly)-(?<date>\d{4}-\d{2}-\d{2})$").captures(value) {
				Some(captures) => (Some(captures["date"].to_owned()), captures["channel"].to_owned()),
				// named channels and releases have their own manifest
				None if regex!(r"^(?:stable|beta|nightly|\d+\.\d+(?:\.\d+)?(?:-beta(?:\.\d+)?)?)$").is_match(value) => (None, value.clone()),
				None => return Err(RustError::NoMatchingVersion(requested.to_string())),
			},
			Version::Prefix(_) => return Err(RustError::NoMatchingVersion(requested.to_string())),
			Version::Native(_) => unreachable!("this backend never parses native versions"),
		};
		let mut url = self.options.dist_url.clone();
		url
			.path_segments_mut()
			.expect("dist_url allows a path")
			.pop_if_empty()
			.push("dist")
			.extend(date)
			.push(&format!("channel-rust-{channel}.toml"));
		Ok(url)
	}

	fn rustup_release_url(&self) -> Url {
		let mut url = self.options.dist_url.clone();
		url
			.path_segments_mut()
			.expect("dist_url allows a path")
			.pop_if_empty()
			.extend(["rustup", "release-stable.toml"]);
		url
	}

	fn rustup_archive_url(&self, version: &str, triple: &str, name: &str) -> Url {
		let mut url = self.options.dist_url.clone();
		url
			.path_segments_mut()
			.expect("dist_url allows a path")
			.pop_if_empty()
			.extend(["rustup", "archive", version, triple, name]);
		url
	}

	async fn manifest(&self, requested: &Version) -> Result<String, RustError> {
		let url = self.manifest_url(requested)?;
		match self._get(url).await {
			// a channel or release without a manifest does not exist
			Err(RustError::Status(StatusCode::NOT_FOUND)) => Err(RustError::NoMatchingVersion(requested.to_string())),
			result => Ok(result?.text().await?),
		}
	}

	async fn rustup_release(&self) -> Result<String, RustError> {
		Ok(self._get(self.rustup_release_url()).await?.text().await?)
	}

	async fn rustup_init_digest(&self, version: &str, triple: &str) -> Result<String, RustError> {
		let url = self.rustup_archive_url(version, triple, &format!("rustup-init{EXE_SUFFIX}.sha256"));
		Ok(self._get(url).await?.text().await?)
	}

	async fn rustup_init(&self, version: &str, triple: &str) -> Result<Response, RustError> {
		let url = self.rustup_archive_url(version, triple, &format!("rustup-init{EXE_SUFFIX}"));
		self._get(url).await
	}

	async fn _get(&self, url: Url) -> Result<Response, RustError> {
		let response = self.http.get(url).send().await?;
		let status = response.status();
		if !status.is_success() {
			return Err(RustError::Status(status));
		}
		Ok(response)
	}
}

#[cfg(test)]
mod client_fixtures {
	use wiremock::matchers::{method, path};
	use wiremock::{Mock, ResponseTemplate};

	use super::*;
	use crate::backend::_fixtures::{http, read_or_record};

	impl RustClient {
		pub(super) fn client() -> Self {
			Self::new(http(), RustOptions::default())
		}

		pub(super) async fn snapshot_manifest(&self, requested: &str) -> String {
			let name = format!("rust_channel_{requested}.toml");
			read_or_record(&name, || async { self.manifest(&Version::parse(requested)).await }).await
		}

		pub(super) async fn snapshot_rustup_release(&self) -> String {
			let name = "rustup_release_stable.toml";
			read_or_record(name, || self.rustup_release()).await
		}

		pub(super) fn mock_rustup_release(&self, response: ResponseTemplate) -> Mock {
			Mock::given(method("GET")).and(path(self.rustup_release_url().path())).respond_with(response)
		}

		pub(super) async fn snapshot_rustup_init_digest(&self, version: &str, triple: &str) -> String {
			let name = format!("rustup_init_{version}_{triple}.sha256");
			read_or_record(&name, || self.rustup_init_digest(version, triple)).await
		}

		pub(super) fn mock_rustup_init_digest(&self, version: &str, triple: &str, response: ResponseTemplate) -> Mock {
			let url = self.rustup_archive_url(version, triple, &format!("rustup-init{EXE_SUFFIX}.sha256"));
			Mock::given(method("GET")).and(path(url.path())).respond_with(response)
		}

		pub(super) fn mock_rustup_init(&self, version: &str, triple: &str, response: ResponseTemplate) -> Mock {
			let url = self.rustup_archive_url(version, triple, &format!("rustup-init{EXE_SUFFIX}"));
			Mock::given(method("GET")).and(path(url.path())).respond_with(response)
		}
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

pub(crate) type RustProgressFn = Arc<dyn Fn(RustProgress) + Send + Sync>;

#[derive(Clone, PartialEq)]
pub(crate) struct RustProgress {
	pub(crate) index: usize,
	pub(crate) stage: RustStage,
	pub(crate) component: Option<String>,
	pub(crate) done: u64,
	pub(crate) total: u64,
	pub(crate) finished: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum RustStage {
	Download,
	Extract,
	Install,
}

#[derive(Debug)]
pub(crate) enum RustError {
	Http(reqwest::Error),
	Parse(toml::de::Error),
	Io(std::io::Error),
	Status(StatusCode),
	InvalidUrl { key: &'static str, url: String },
	NoMatchingVersion(String),
	InvalidVersion(String),
	ChecksumMismatch { checksum: String, digest: String },
	Command { status: ExitStatus, stderr: String },
	// shared by every tool when installing rustup fails
	RustupInstall(Arc<RustError>),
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
			Self::Http(error) => write!(f, "rust request failed:\n{error}"),
			Self::Parse(error) => write!(f, "rust dist parse failed:\n{error}"),
			Self::Io(error) => write!(f, "rustup install failed:\n{error}"),
			Self::Status(status) => write!(f, "rust dist returned {status}"),
			Self::InvalidUrl { key, url } => write!(f, "invalid url '{url}' in {key}"),
			Self::NoMatchingVersion(version) => write!(f, "no rust toolchain found matching version '{version}'"),
			Self::InvalidVersion(version) => write!(f, "unrecognized rust version '{version}' in channel manifest"),
			Self::ChecksumMismatch { checksum, digest } => write!(f, "sha256 mismatch for rustup-init: expected {checksum}, got {digest}"),
			Self::Command { status, stderr } if stderr.is_empty() => write!(f, "rustup exited with {status}"),
			Self::Command { status, stderr } => write!(f, "rustup exited with {status}:\n{stderr}"),
			Self::RustupInstall(error) => write!(f, "{error}"),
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
			Self::InvalidUrl { .. } => None,
			Self::NoMatchingVersion(_) => None,
			Self::InvalidVersion(_) => None,
			Self::ChecksumMismatch { .. } => None,
			Self::Command { .. } => None,
			Self::RustupInstall(error) => error.source(),
		}
	}
}

#[cfg(test)]
mod tests {
	use std::sync::Mutex;

	use wiremock::matchers::{method, path};
	use wiremock::{Mock, MockServer, ResponseTemplate};

	use super::*;
	use crate::backend::_fixtures::http;

	fn _backend(server: &MockServer) -> RustBackend {
		RustBackend::new(http(), RustOptions {
			dist_url: server.uri().parse().unwrap(),
		})
	}

	fn _identity(requested: &str) -> RustIdentity {
		RustIdentity {
			profile: RustProfile::Default,
			components: Vec::new(),
			targets: Vec::new(),
			requested: Version::parse(requested),
		}
	}

	#[tokio::test]
	async fn resolves_lock_version_per_channel() {
		let server = MockServer::start().await;
		let rust = RustClient::client();
		let stable = rust.snapshot_manifest("1.100.1").await;
		let beta = rust.snapshot_manifest("1.101.0-beta.5").await;
		let nightly = rust.snapshot_manifest("nightly-2026-12-08").await;
		// the moving channels serve the pinned manifests so the expected versions never change
		let manifests = [
			("/dist/channel-rust-stable.toml", &stable),
			("/dist/channel-rust-1.100.toml", &stable),
			("/dist/channel-rust-1.100.1.toml", &stable),
			("/dist/2026-11-27/channel-rust-stable.toml", &stable),
			("/dist/channel-rust-beta.toml", &beta),
			("/dist/channel-rust-1.101.0-beta.5.toml", &beta),
			("/dist/2026-12-05/channel-rust-beta.toml", &beta),
			("/dist/channel-rust-nightly.toml", &nightly),
			("/dist/2026-12-08/channel-rust-nightly.toml", &nightly),
		];
		for (manifest_path, manifest) in manifests {
			Mock::given(method("GET"))
				.and(path(manifest_path))
				.respond_with(ResponseTemplate::new(200).set_body_string(manifest.as_str()))
				.mount(&server)
				.await;
		}
		// a release without a manifest does not exist
		Mock::given(method("GET"))
			.and(path("/dist/channel-rust-1.200.toml"))
			.respond_with(ResponseTemplate::new(404))
			.expect(1)
			.mount(&server)
			.await;
		// the server fails the test on drop if a request that names no channel or release was sent
		Mock::given(method("GET"))
			.respond_with(ResponseTemplate::new(404))
			.expect(0)
			.mount(&server)
			.await;
		let backend = _backend(&server);
		let cases = [
			("latest", "1.100.1"),
			("1.100", "1.100.1"),
			("=1.100.1", "1.100.1"),
			("stable-2026-11-27", "1.100.1"),
			("beta", "1.101.0-beta.5"),
			("1.101.0-beta.5", "1.101.0-beta.5"),
			("beta-2026-12-05", "1.101.0-beta.5"),
			("nightly", "nightly-2026-12-08"),
			("nightly-2026-12-08", "nightly-2026-12-08"),
		];
		for (requested, expected) in cases {
			let identity = _identity(requested);
			let lock = backend.resolve(&identity).await.unwrap();
			assert_eq!(lock.identity, identity, "{requested}");
			assert_eq!(lock.version, expected, "{requested}");
		}
		for requested in ["1.200", "1", "1.100.1.0", "stable-2026-11", "toolchain"] {
			let error = backend.resolve(&_identity(requested)).await.unwrap_err();
			assert!(matches!(error, RustError::NoMatchingVersion(_)), "{requested}:\n{error}");
		}
	}

	#[tokio::test]
	async fn verifies_rustup_init_checksum() {
		let rust = RustClient::client();
		let release = rust.snapshot_rustup_release().await;
		let version = toml::from_str::<RustupRelease>(&release).unwrap().version;
		let target = LockTarget::X86_64WindowsMsvc;
		let triple = RustPlatform::from_lock_target(target).triple;
		let digest = rust.snapshot_rustup_init_digest(&version, triple).await;
		let checksum = digest.split_whitespace().next().unwrap().to_owned();
		let binary = b"rustup-init";
		let dir = tempfile::tempdir().unwrap();
		let rustup_init_path = dir.path().join("rustup-init");
		let events = Arc::new(Mutex::new(Vec::new()));
		let progress: RustProgressFn = {
			let events = Arc::clone(&events);
			Arc::new(move |event: RustProgress| events.lock().unwrap().push((event.done, event.total)))
		};
		// a mismatched checksum removes the download
		let server = MockServer::start().await;
		let response = ResponseTemplate::new(200).set_body_string(&release);
		rust.mock_rustup_release(response).mount(&server).await;
		let response = ResponseTemplate::new(200).set_body_string(&digest);
		rust.mock_rustup_init_digest(&version, triple, response).mount(&server).await;
		let response = ResponseTemplate::new(200).set_body_bytes(binary);
		rust.mock_rustup_init(&version, triple, response).mount(&server).await;
		let client = RustClient::new(http(), RustOptions {
			dist_url: server.uri().parse().unwrap(),
		});
		let error = _download_rustup_init(&client, target, &rustup_init_path, &progress).await.unwrap_err();
		let mismatched = matches!(&error, RustError::ChecksumMismatch { checksum: expected, .. } if *expected == checksum);
		assert!(mismatched, "{error}");
		assert!(!rustup_init_path.exists());
		// a matching checksum keeps the download
		let hash: String = Sha256::digest(binary).iter().map(|byte| format!("{byte:02x}")).collect();
		let digest = digest.replace(&checksum, &hash);
		let server = MockServer::start().await;
		let response = ResponseTemplate::new(200).set_body_string(&release);
		rust.mock_rustup_release(response).mount(&server).await;
		let response = ResponseTemplate::new(200).set_body_string(&digest);
		rust.mock_rustup_init_digest(&version, triple, response).mount(&server).await;
		let response = ResponseTemplate::new(200).set_body_bytes(binary);
		rust.mock_rustup_init(&version, triple, response).mount(&server).await;
		let client = RustClient::new(http(), RustOptions {
			dist_url: server.uri().parse().unwrap(),
		});
		events.lock().unwrap().clear();
		_download_rustup_init(&client, target, &rustup_init_path, &progress).await.unwrap();
		assert_eq!(std::fs::read(&rustup_init_path).unwrap(), binary);
		// the row shows before the first response and ends at the full size
		let events = events.lock().unwrap();
		assert_eq!(events.first(), Some(&(0, 0)));
		assert_eq!(events.last(), Some(&(binary.len() as u64, binary.len() as u64)));
	}

	#[tokio::test]
	async fn fails_every_tool_when_rustup_install_fails() {
		// the release is fetched once and its error is shared by every tool
		let server = MockServer::start().await;
		let rust = RustClient::client();
		rust.mock_rustup_release(ResponseTemplate::new(500)).expect(1).mount(&server).await;
		let tools = ["1.100.1", "1.101.0-beta.5", "nightly-2026-12-08"].map(|version| {
			LockedTool::Rust(RustLock {
				identity: _identity(version),
				version: version.to_owned(),
			})
		});
		let env = BTreeMap::new();
		let entries: Vec<_> = tools.iter().map(|tool| (tool, &env)).collect();
		let events = Arc::new(Mutex::new(Vec::new()));
		let progress: RustProgressFn = {
			let events = Arc::clone(&events);
			Arc::new(move |event: RustProgress| events.lock().unwrap().push((event.index, event.finished)))
		};
		let dir = tempfile::tempdir().unwrap();
		let backend = _backend(&server);
		let results = backend
			.install_toolchains(
				&entries,
				LockTarget::X86_64WindowsMsvc,
				&Semaphore::new(8),
				&rayon::ThreadPoolBuilder::new().build().unwrap(),
				dir.path(),
				dir.path(),
				progress,
			)
			.await;
		assert_eq!(results.len(), tools.len());
		for result in &results {
			let shared = matches!(result, Err(RustError::RustupInstall(error)) if matches!(**error, RustError::Status(StatusCode::INTERNAL_SERVER_ERROR)));
			assert!(shared, "{result:?}");
		}
		// every row finishes once so the bar counts each tool
		let finished: Vec<usize> = events
			.lock()
			.unwrap()
			.iter()
			.filter(|(_, finished)| *finished)
			.map(|(index, _)| *index)
			.collect();
		assert_eq!(finished, [0, 1, 2]);
	}
}

#[cfg(test)]
mod unit_tests {
	use indoc::indoc;

	use super::*;

	const TRIPLE: &str = "x86_64-pc-windows-msvc";

	fn _write_components(install_dir: &Path, version: &str, components: &str) {
		let toolchain = install_dir.join("rustup").join("toolchains").join(format!("{version}-{TRIPLE}"));
		let rustlib = toolchain.join("lib").join("rustlib");
		std::fs::create_dir_all(&rustlib).unwrap();
		std::fs::write(rustlib.join("components"), components).unwrap();
	}

	fn _lock(version: &str, profile: RustProfile, components: &[&str], targets: &[&str]) -> RustLock {
		RustLock {
			identity: RustIdentity {
				profile,
				components: components.iter().map(|&component| component.to_owned()).collect(),
				targets: targets.iter().map(|&target| target.to_owned()).collect(),
				requested: Version::parse(version),
			},
			version: version.to_owned(),
		}
	}

	#[test]
	fn checks_installed_toolchain_components() {
		let dir = tempfile::tempdir().unwrap();
		// lines as rustup writes them where only rust-src has no target suffix
		_write_components(dir.path(), "1.98.1", indoc! {"
			cargo-x86_64-pc-windows-msvc
			clippy-preview-x86_64-pc-windows-msvc
			rust-docs-x86_64-pc-windows-msvc
			rust-src
			rust-std-x86_64-pc-windows-msvc
			rustc-x86_64-pc-windows-msvc
			rustfmt-preview-x86_64-pc-windows-msvc
		"});
		_write_components(dir.path(), "1.100.0", indoc! {"
			cargo-x86_64-pc-windows-msvc
			llvm-tools-preview-x86_64-pc-windows-msvc
			rust-src
			rust-std-wasm32-unknown-unknown
			rust-std-x86_64-pc-windows-msvc
			rustc-x86_64-pc-windows-msvc
		"});
		let cases = [
			// the default profile needs its docs, clippy and rustfmt
			(_lock("1.98.1", RustProfile::Default, &[], &[]), true),
			(_lock("1.100.0", RustProfile::Default, &[], &[]), false),
			(_lock("1.100.0", RustProfile::Minimal, &[], &[]), true),
			// components match without the target and preview suffixes
			(_lock("1.98.1", RustProfile::Default, &["rust-src"], &[]), true),
			(_lock("1.98.1", RustProfile::Default, &["llvm-tools"], &[]), false),
			(_lock("1.100.0", RustProfile::Minimal, &["llvm-tools", "rust-src"], &[]), true),
			(_lock("1.100.0", RustProfile::Minimal, &["llvm-tools-preview"], &[]), true),
			// a target needs its rust-std except the host which every profile includes
			(_lock("1.98.1", RustProfile::Default, &[], &[TRIPLE]), true),
			(_lock("1.98.1", RustProfile::Default, &[], &["wasm32-unknown-unknown"]), false),
			(_lock("1.100.0", RustProfile::Minimal, &[], &["wasm32-unknown-unknown"]), true),
			// a toolchain without a components file is not installed
			(_lock("1.101.0", RustProfile::Minimal, &[], &[]), false),
		];
		for (lock, expected) in cases {
			let installed = toolchain_installed(dir.path(), &lock, LockTarget::X86_64WindowsMsvc);
			let identity = &lock.identity;
			assert_eq!(
				installed, expected,
				"{} {:?} {:?} {:?}",
				lock.version, identity.profile, identity.components, identity.targets
			);
		}
	}

	#[test]
	fn parses_rustup_progress_frames() {
		const MIB: u64 = 1 << 20;
		let frame = indoc! {"
		                          cargo downloading [###            ]   15.00 MiB (4.21 MiB/s, ETA: 3s)
		                       rust-src pending installation             3.00 MiB
		                       rust-std unpacking   [##########     ]   30.00 MiB (12.00 MiB/s, ETA: 0s)
		rust-std-wasm32-unknown-unknown installing -                    20.00 MiB
		                          rustc installed                       60.00 MiB
		                      rust-docs download failed after 2s
		1.100.1-x86_64-pc-windows-msvc installed - rustc 1.100.1 (20ddd0171 2026-11-25)
		"};
		let events: Vec<_> = _parse_rustup_frame(0, frame)
			.into_iter()
			.map(|(event, rate)| (event.component, event.stage, event.done, event.total, event.finished, rate))
			.collect();
		let expected = [
			(Some("cargo".to_owned()), RustStage::Download, 2 * MIB, 15 * MIB, false, (4.21 * MIB as f64) as u64),
			(Some("rust-src".to_owned()), RustStage::Download, 3 * MIB, 3 * MIB, false, 0),
			(Some("rust-std".to_owned()), RustStage::Extract, 18 * MIB, 30 * MIB, false, 12 * MIB),
			(Some("rust-std-wasm32-unknown-unknown".to_owned()), RustStage::Install, 20 * MIB, 20 * MIB, false, 0),
			(Some("rustc".to_owned()), RustStage::Install, 60 * MIB, 60 * MIB, true, 0),
		];
		assert_eq!(events, expected);
	}
}
