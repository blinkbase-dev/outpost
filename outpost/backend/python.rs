use std::collections::BTreeMap;
use std::path::PathBuf;
use std::str::FromStr;
use std::{env, fmt};

use futures_util::future::try_join_all;
use reqwest::header::CONTENT_LENGTH;
use reqwest::{Client, StatusCode, Url};
use serde::{Deserialize, Serialize};
use tokio::sync::OnceCell;

use super::_backend::ArchiveFormat;
use super::github::tag_component;
use crate::tools::lock::{self, LockTarget, PythonAsset, PythonLock};
use crate::tools::tool_spec::PythonIdentity;
use crate::tools::version::Version;

pub(crate) struct PythonBackend {
	client: PythonClient,
	// requests in one install share a single metadata download
	metadata: OnceCell<String>,
}

impl PythonBackend {
	pub(crate) fn new(http: Client, options: PythonOptions) -> Self {
		Self {
			client: PythonClient::new(http, options),
			metadata: OnceCell::new(),
		}
	}

	pub(crate) async fn resolve(&self, identity: &PythonIdentity) -> Result<PythonLock, PythonError> {
		let metadata: BTreeMap<String, PythonDownloadMetadata> = serde_json::from_str(self._metadata().await?)?;
		let variant = identity.variant.to_string();
		let releases: Vec<PythonDownloadMetadata> = metadata
			.into_values()
			.filter(|metadata| metadata.name == "cpython" && metadata.variant.as_deref().unwrap_or_default() == variant)
			.collect();
		// the version and build come from the requested level so its builds exist
		let leveled: Vec<&PythonDownloadMetadata> = releases
			.iter()
			.filter(|metadata| metadata.x86_64_level() == identity.x86_64_level.to_string())
			.collect();
		let picked = _pick_release(leveled.iter().copied(), &identity.requested).ok_or_else(|| PythonError::NoMatchingVersion(identity.requested.to_string()))?;
		let version = picked.version();
		// platforms share the build of a version, and the newest wins if they ever differ
		let build = leveled
			.iter()
			.filter(|metadata| metadata.version() == version)
			.map(|metadata| metadata.build.as_str())
			.max()
			.unwrap_or(&picked.build)
			.to_owned();
		// every level is locked so the host picks the configured one where level builds exist
		let mut assets = Vec::new();
		for x86_64_level in PythonX86_64Level::ALL {
			assets.extend(lock::select_assets(
				x86_64_level.targets(),
				|target| {
					let platform = PythonPlatform::from_lock_target(target);
					let metadata = releases.iter().find(|metadata| {
						metadata.version() == version
							&& metadata.build == build
							&& metadata.x86_64_level() == x86_64_level.to_string()
							&& metadata.os == platform.os
							&& metadata.arch.family == platform.arch
							&& metadata.libc == platform.libc
					})?;
					let format = ArchiveFormat::from_name(&metadata.url)?;
					Some(PythonAsset {
						targets: vec![target],
						x86_64_level,
						url: metadata.url.clone(),
						size: 0,
						format,
						// a download published without a checksum installs unverified
						integrity: metadata.sha256.as_deref().map(|hex| format!("sha256:{hex}")).unwrap_or_default(),
					})
				},
				|asset| (asset.url.as_str(), &mut asset.targets),
			));
		}
		if assets.is_empty() {
			return Err(PythonError::NoAsset {
				version,
				x86_64_level: identity.x86_64_level,
			});
		}
		// the metadata lists no sizes so every archive is asked for its own at once
		let sizes = try_join_all(assets.iter().map(|asset| self.client.size(&asset.url))).await?;
		for (asset, size) in assets.iter_mut().zip(sizes) {
			asset.size = size;
		}
		Ok(PythonLock {
			identity: identity.clone(),
			version,
			build,
			assets,
		})
	}

	async fn _metadata(&self) -> Result<&str, PythonError> {
		self.metadata.get_or_try_init(|| self.client.metadata()).await.map(String::as_str)
	}
}

fn _pick_release<'a>(mut downloads: impl Iterator<Item = &'a PythonDownloadMetadata>, version: &Version) -> Option<&'a PythonDownloadMetadata> {
	match version {
		Version::Latest => _pick_highest(downloads, |_| true),
		Version::Prefix(prefix) => _pick_highest(downloads, |download| prefix.matches_semver(&download.version()).is_some()),
		Version::Exact(exact) => downloads.find(|download| download.version() == *exact),
		Version::Native(_) => unreachable!("this backend never parses native versions"),
	}
}

// prereleases install only by exact version
fn _pick_highest<'a>(
	downloads: impl Iterator<Item = &'a PythonDownloadMetadata>,
	keep: impl Fn(&PythonDownloadMetadata) -> bool,
) -> Option<&'a PythonDownloadMetadata> {
	downloads
		.filter(|download| download.prerelease.is_empty() && keep(download))
		.max_by_key(|download| (download.major, download.minor, download.patch))
}

// builds, variants and levels of the same version install beside each other
pub(crate) fn install_path(target: LockTarget, lock: &PythonLock) -> PathBuf {
	let x86_64_level = lock.identity.x86_64_level.for_target(target);
	let mut name = format!("{}+{}", lock.version, lock.build);
	if lock.identity.variant != PythonVariant::Default {
		name = format!("{name}+{}", lock.identity.variant);
	}
	if x86_64_level != PythonX86_64Level::V1 {
		name = format!("{name}+{x86_64_level}");
	}
	PathBuf::from("core_python").join(tag_component(&name))
}

pub(crate) fn asset_for(target: LockTarget, lock: &PythonLock) -> Result<Option<PythonAsset>, PythonError> {
	let x86_64_level = lock.identity.x86_64_level.for_target(target);
	if !x86_64_level.supported() {
		return Err(PythonError::UnsupportedCpu(lock.identity.x86_64_level));
	}
	Ok(
		lock
			.assets
			.iter()
			.find(|asset| asset.x86_64_level == x86_64_level && asset.targets.contains(&target))
			.cloned(),
	)
}

// debug builds ship only full archives which keep the install beside build artifacts
pub(crate) fn search_paths(variant: PythonVariant) -> Vec<PathBuf> {
	match variant {
		PythonVariant::Debug | PythonVariant::FreethreadedDebug => vec![PathBuf::from("install")],
		PythonVariant::Default | PythonVariant::Freethreaded => vec![PathBuf::new()],
	}
}

// core:python@3.15, core:python+freethreaded@3.15 (x86_64 v3)
pub(crate) fn display_name(variant: PythonVariant, version: Option<&dyn fmt::Display>, x86_64_level: PythonX86_64Level) -> String {
	let mut name = match variant {
		PythonVariant::Default => "core:python".to_owned(),
		variant => format!("core:python+{variant}"),
	};
	if let Some(version) = version {
		name = format!("{name}@{version}");
	}
	if x86_64_level != PythonX86_64Level::V1 {
		name = format!("{name} (x86_64 {x86_64_level})");
	}
	name
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum PythonVariant {
	#[default]
	#[serde(rename = "")]
	Default,
	Debug,
	Freethreaded,
	#[serde(rename = "freethreaded+debug")]
	FreethreadedDebug,
}

impl fmt::Display for PythonVariant {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(match self {
			Self::Default => "",
			Self::Debug => "debug",
			Self::Freethreaded => "freethreaded",
			Self::FreethreadedDebug => "freethreaded+debug",
		})
	}
}

// the default variant has no name so only suffixes parse
impl FromStr for PythonVariant {
	type Err = ();

	fn from_str(variant: &str) -> Result<Self, Self::Err> {
		match variant {
			"debug" => Ok(Self::Debug),
			"freethreaded" => Ok(Self::Freethreaded),
			"freethreaded+debug" => Ok(Self::FreethreadedDebug),
			_ => Err(()),
		}
	}
}

// x86_64 microarchitecture levels where each level adds instructions to the one below
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum PythonX86_64Level {
	#[default]
	V1,
	V2,
	V3,
	V4,
}

impl PythonX86_64Level {
	pub(crate) const ALL: [Self; 4] = [Self::V1, Self::V2, Self::V3, Self::V4];
	// level builds exist only for x86_64 linux so other platforms take the baseline
	const TARGETS: [LockTarget; 2] = [LockTarget::X86_64LinuxGnu, LockTarget::X86_64LinuxMusl];

	pub(crate) fn for_target(self, target: LockTarget) -> Self {
		if Self::TARGETS.contains(&target) { self } else { Self::V1 }
	}

	fn targets(self) -> &'static [LockTarget] {
		match self {
			Self::V1 => &LockTarget::ALL,
			Self::V2 | Self::V3 | Self::V4 => &Self::TARGETS,
		}
	}

	#[cfg(target_arch = "x86_64")]
	pub(crate) fn supported(self) -> bool {
		let v2 = || {
			is_x86_feature_detected!("cmpxchg16b")
				&& is_x86_feature_detected!("popcnt")
				&& is_x86_feature_detected!("sse3")
				&& is_x86_feature_detected!("ssse3")
				&& is_x86_feature_detected!("sse4.1")
				&& is_x86_feature_detected!("sse4.2")
		};
		let v3 = || {
			is_x86_feature_detected!("avx")
				&& is_x86_feature_detected!("avx2")
				&& is_x86_feature_detected!("bmi1")
				&& is_x86_feature_detected!("bmi2")
				&& is_x86_feature_detected!("f16c")
				&& is_x86_feature_detected!("fma")
				&& is_x86_feature_detected!("lzcnt")
				&& is_x86_feature_detected!("movbe")
				&& is_x86_feature_detected!("xsave")
		};
		let v4 = || {
			is_x86_feature_detected!("avx512f")
				&& is_x86_feature_detected!("avx512bw")
				&& is_x86_feature_detected!("avx512cd")
				&& is_x86_feature_detected!("avx512dq")
				&& is_x86_feature_detected!("avx512vl")
		};
		(self < Self::V2 || v2()) && (self < Self::V3 || v3()) && (self < Self::V4 || v4())
	}

	// other architectures run only the baseline
	#[cfg(not(target_arch = "x86_64"))]
	pub(crate) fn supported(self) -> bool {
		self == Self::V1
	}
}

impl fmt::Display for PythonX86_64Level {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(match self {
			Self::V1 => "v1",
			Self::V2 => "v2",
			Self::V3 => "v3",
			Self::V4 => "v4",
		})
	}
}

// maps the target to the os, arch and libc names python-build-standalone uses
struct PythonPlatform {
	os: &'static str,
	arch: &'static str,
	libc: &'static str,
}

impl PythonPlatform {
	fn from_lock_target(target: LockTarget) -> Self {
		let (os, arch, libc) = match target {
			LockTarget::X86_64LinuxGnu => ("linux", "x86_64", "gnu"),
			LockTarget::Aarch64LinuxGnu => ("linux", "aarch64", "gnu"),
			LockTarget::X86_64LinuxMusl => ("linux", "x86_64", "musl"),
			LockTarget::Aarch64LinuxMusl => ("linux", "aarch64", "musl"),
			LockTarget::X86_64Macos => ("darwin", "x86_64", "none"),
			LockTarget::Aarch64Macos => ("darwin", "aarch64", "none"),
			LockTarget::X86_64WindowsMsvc => ("windows", "x86_64", "none"),
			LockTarget::Aarch64WindowsMsvc => ("windows", "aarch64", "none"),
		};
		Self { os, arch, libc }
	}
}

#[derive(Clone)]
pub(crate) struct PythonOptions {
	metadata_url: Url,
	download_url: Url,
}

impl PythonOptions {
	pub(crate) fn from_process() -> Result<Self, PythonError> {
		let mut options = Self::default();
		for (key, option) in [
			("OUTPOST_PYTHON_METADATA_URL", &mut options.metadata_url),
			("OUTPOST_PYTHON_DOWNLOAD_URL", &mut options.download_url),
		] {
			let Some(url) = env::var(key).ok().filter(|url| !url.trim().is_empty()) else {
				continue;
			};
			*option = Url::parse(&url)
				.ok()
				.filter(|url| !url.cannot_be_a_base())
				.ok_or(PythonError::InvalidUrl { key, url })?;
		}
		Ok(options)
	}

	pub(crate) fn asset_url_prefix(&self, version: &str, build: &str) -> Url {
		let mut url = self.download_url.clone();
		url
			.path_segments_mut()
			.expect("download_url allows a path")
			.pop_if_empty()
			.extend([build, &format!("cpython-{version}")]);
		url
	}
}

impl Default for PythonOptions {
	fn default() -> Self {
		Self {
			// uv keeps the list of python-build-standalone downloads here
			metadata_url: Url::parse("https://raw.githubusercontent.com/astral-sh/uv/main/crates/uv-python-managed/download-metadata.json")
				.expect("default url is valid"),
			download_url: Url::parse("https://github.com/astral-sh/python-build-standalone/releases/download").expect("default url is valid"),
		}
	}
}

struct PythonClient {
	http: Client,
	options: PythonOptions,
}

impl PythonClient {
	fn new(http: Client, options: PythonOptions) -> Self {
		Self { http, options }
	}

	async fn metadata(&self) -> Result<String, PythonError> {
		let response = self.http.get(self.options.metadata_url.clone()).send().await?;
		let status = response.status();
		if !status.is_success() {
			return Err(PythonError::Status(status));
		}
		Ok(response.text().await?)
	}

	// reqwest reports a zero length for head responses so the header is read directly
	async fn size(&self, url: &str) -> Result<u64, PythonError> {
		let response = self.http.head(url).send().await?;
		let status = response.status();
		if !status.is_success() {
			return Err(PythonError::Status(status));
		}
		response
			.headers()
			.get(CONTENT_LENGTH)
			.and_then(|value| value.to_str().ok())
			.and_then(|value| value.parse().ok())
			.ok_or_else(|| PythonError::MissingSize(url.to_owned()))
	}
}

#[cfg(test)]
mod client_fixtures {
	use wiremock::matchers::{method, path};
	use wiremock::{Mock, ResponseTemplate};

	use super::*;
	use crate::backend::_fixtures::{http, read_or_record};

	impl PythonClient {
		pub(super) fn client() -> Self {
			Self::new(http(), PythonOptions::default())
		}

		pub(super) async fn snapshot_metadata(&self) -> String {
			let name = "python_download_metadata.json";
			read_or_record(name, || self.metadata()).await
		}

		pub(super) fn mock_metadata(&self, response: ResponseTemplate) -> Mock {
			Mock::given(method("GET")).and(path("/download-metadata.json")).respond_with(response)
		}

		pub(super) fn mock_size(&self, response: ResponseTemplate) -> Mock {
			Mock::given(method("HEAD")).respond_with(response)
		}
	}
}

// one entry of download-metadata.json
#[derive(Deserialize)]
struct PythonDownloadMetadata {
	name: String,
	arch: PythonDownloadArch,
	os: String,
	libc: String,
	major: u64,
	minor: u64,
	patch: u64,
	prerelease: String,
	url: String,
	sha256: Option<String>,
	variant: Option<String>,
	build: String,
}

impl PythonDownloadMetadata {
	fn x86_64_level(&self) -> &str {
		self.arch.variant.as_deref().unwrap_or("v1")
	}

	fn version(&self) -> String {
		format!("{}.{}.{}{}", self.major, self.minor, self.patch, self.prerelease)
	}
}

#[derive(Deserialize)]
struct PythonDownloadArch {
	family: String,
	variant: Option<String>, // microarchitecture levels such as v3 for x86_64
}

#[derive(Debug)]
pub(crate) enum PythonError {
	Http(reqwest::Error),
	Parse(serde_json::Error),
	Status(StatusCode),
	InvalidUrl { key: &'static str, url: String },
	UnsupportedCpu(PythonX86_64Level),
	NoMatchingVersion(String),
	NoAsset { version: String, x86_64_level: PythonX86_64Level },
	MissingSize(String),
}

impl From<reqwest::Error> for PythonError {
	fn from(error: reqwest::Error) -> Self {
		Self::Http(error)
	}
}

impl From<serde_json::Error> for PythonError {
	fn from(error: serde_json::Error) -> Self {
		Self::Parse(error)
	}
}

impl fmt::Display for PythonError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Http(error) => write!(f, "python request failed:\n{error}"),
			Self::Parse(error) => write!(f, "python metadata parse failed:\n{error}"),
			Self::Status(status) => write!(f, "python request returned {status}"),
			Self::InvalidUrl { key, url } => write!(f, "invalid url '{url}' in {key}"),
			Self::UnsupportedCpu(x86_64_level) => write!(f, "this cpu does not support x86_64 {x86_64_level} builds of python"),
			Self::NoMatchingVersion(version) => write!(f, "no python release found matching version '{version}'"),
			Self::NoAsset {
				version,
				x86_64_level: PythonX86_64Level::V1,
			} => write!(f, "no python {version} build for a supported platform"),
			Self::NoAsset { version, x86_64_level } => write!(f, "no python {version} {x86_64_level} build for a supported platform"),
			Self::MissingSize(url) => write!(f, "python download returned no size for '{url}'"),
		}
	}
}

impl std::error::Error for PythonError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		match self {
			Self::Http(error) => Some(error),
			Self::Parse(error) => Some(error),
			Self::Status(_) => None,
			Self::InvalidUrl { .. } => None,
			Self::UnsupportedCpu(_) => None,
			Self::NoMatchingVersion(_) => None,
			Self::NoAsset { .. } => None,
			Self::MissingSize(_) => None,
		}
	}
}

#[cfg(test)]
mod tests {
	use wiremock::{MockServer, ResponseTemplate};

	use super::*;
	use crate::backend::_fixtures::http;

	const RELEASES_URL: &str = "https://github.com/astral-sh/python-build-standalone/releases/download";

	fn _backend(server: &MockServer) -> PythonBackend {
		PythonBackend::new(http(), PythonOptions {
			metadata_url: format!("{}/download-metadata.json", server.uri()).parse().unwrap(),
			..PythonOptions::default()
		})
	}

	#[tokio::test]
	async fn resolves_archive_from_snapshot() {
		let server = MockServer::start().await;
		let python = PythonClient::client();
		let metadata = python.snapshot_metadata().await;
		let downloads: BTreeMap<String, PythonDownloadMetadata> = serde_json::from_str(&metadata).unwrap();
		// the archive urls point at the mock server so the size requests stay local
		let response = ResponseTemplate::new(200).set_body_string(metadata.replace(RELEASES_URL, &server.uri()));
		python.mock_metadata(response).mount(&server).await;
		let response = ResponseTemplate::new(200).insert_header("content-length", "1234");
		python.mock_size(response).mount(&server).await;
		let identity = PythonIdentity {
			variant: PythonVariant::Default,
			x86_64_level: PythonX86_64Level::V1,
			requested: Version::parse("3.14.10"),
		};
		let backend = _backend(&server);
		let res = backend.resolve(&identity).await.unwrap();
		let platforms = [
			(LockTarget::X86_64LinuxGnu, "linux-x86_64-gnu"),
			(LockTarget::Aarch64LinuxGnu, "linux-aarch64-gnu"),
			(LockTarget::X86_64LinuxMusl, "linux-x86_64-musl"),
			(LockTarget::Aarch64LinuxMusl, "linux-aarch64-musl"),
			(LockTarget::X86_64Macos, "darwin-x86_64-none"),
			(LockTarget::Aarch64Macos, "darwin-aarch64-none"),
			(LockTarget::X86_64WindowsMsvc, "windows-x86_64-none"),
			(LockTarget::Aarch64WindowsMsvc, "windows-aarch64-none"),
		];
		let asset = |target, platform: &str, x86_64_level| {
			let download = &downloads[&format!("cpython-3.14.10-{platform}")];
			let url = download.url.replace(RELEASES_URL, &server.uri());
			PythonAsset {
				targets: vec![target],
				x86_64_level,
				url,
				size: 1234,
				format: ArchiveFormat::TarGz,
				integrity: format!("sha256:{}", download.sha256.as_deref().unwrap()),
			}
		};
		// every target locks the install only archive and checksum of its own platform
		let mut expected: Vec<PythonAsset> = platforms
			.into_iter()
			.map(|(target, platform)| asset(target, platform, PythonX86_64Level::V1))
			.collect();
		// x86_64 linux also locks a build of each level above v1
		for x86_64_level in [PythonX86_64Level::V2, PythonX86_64Level::V3, PythonX86_64Level::V4] {
			expected.push(asset(LockTarget::X86_64LinuxGnu, &format!("linux-x86_64_{x86_64_level}-gnu"), x86_64_level));
			expected.push(asset(LockTarget::X86_64LinuxMusl, &format!("linux-x86_64_{x86_64_level}-musl"), x86_64_level));
		}
		assert_eq!((res.version.as_str(), res.build.as_str()), ("3.14.10", "20261124"));
		assert_eq!(res.assets, expected);
	}

	#[tokio::test]
	async fn resolves_variant_from_snapshot() {
		let server = MockServer::start().await;
		let python = PythonClient::client();
		let metadata = python.snapshot_metadata().await;
		let downloads: BTreeMap<String, PythonDownloadMetadata> = serde_json::from_str(&metadata).unwrap();
		let response = ResponseTemplate::new(200).set_body_string(metadata.replace(RELEASES_URL, &server.uri()));
		python.mock_metadata(response).mount(&server).await;
		let response = ResponseTemplate::new(200).insert_header("content-length", "1234");
		python.mock_size(response).mount(&server).await;
		// archive paths come from the snapshot entry for each variant
		let archive_path = |key: &str| downloads[key].url.strip_prefix(RELEASES_URL).unwrap().to_owned();
		let freethreaded_key = "cpython-3.14.10+freethreaded-linux-x86_64-gnu";
		let freethreaded_path = archive_path(freethreaded_key);
		let backend = _backend(&server);
		let identity = |variant| PythonIdentity {
			variant,
			x86_64_level: PythonX86_64Level::V1,
			requested: Version::parse("3.14.10"),
		};
		// freethreaded ships an install only archive like the default build
		let res = backend.resolve(&identity(PythonVariant::Freethreaded)).await.unwrap();
		let asset = res
			.assets
			.iter()
			.find(|asset| asset.x86_64_level == PythonX86_64Level::V1 && asset.targets.contains(&LockTarget::X86_64LinuxGnu))
			.unwrap();
		assert_eq!(res.version, "3.14.10");
		assert_eq!(asset.url, format!("{}{freethreaded_path}", server.uri()));
		assert_eq!(asset.format, ArchiveFormat::TarGz);
		assert_eq!(asset.integrity.strip_prefix("sha256:"), downloads[freethreaded_key].sha256.as_deref());
		// debug builds ship only full archives
		let expected = [
			(PythonVariant::Debug, "cpython-3.14.10+debug-linux-x86_64-gnu"),
			(PythonVariant::FreethreadedDebug, "cpython-3.14.10+freethreaded+debug-linux-x86_64-gnu"),
		];
		for (variant, key) in expected {
			let debug_path = archive_path(key);
			let res = backend.resolve(&identity(variant)).await.unwrap();
			let asset = res
				.assets
				.iter()
				.find(|asset| asset.x86_64_level == PythonX86_64Level::V1 && asset.targets.contains(&LockTarget::X86_64LinuxGnu))
				.unwrap();
			assert_eq!(asset.url, format!("{}{debug_path}", server.uri()), "{variant:?}");
			assert_eq!(asset.format, ArchiveFormat::TarZst, "{variant:?}");
			assert_eq!(asset.integrity.strip_prefix("sha256:"), downloads[key].sha256.as_deref(), "{variant:?}");
		}
	}

	#[tokio::test]
	async fn fetches_metadata_once() {
		let server = MockServer::start().await;
		let python = PythonClient::client();
		// the server fails the test on drop unless the metadata was fetched exactly once
		let metadata = python.snapshot_metadata().await;
		let response = ResponseTemplate::new(200).set_body_string(metadata.replace(RELEASES_URL, &server.uri()));
		python.mock_metadata(response).expect(1).mount(&server).await;
		let response = ResponseTemplate::new(200).insert_header("content-length", "1234");
		python.mock_size(response).mount(&server).await;
		let backend = _backend(&server);
		let identity = |version| PythonIdentity {
			variant: PythonVariant::Default,
			x86_64_level: PythonX86_64Level::V1,
			requested: Version::parse(version),
		};
		let (exact, prefix) = (identity("3.14.10"), identity("3.13"));
		// install resolves requests concurrently so both wait on one download
		let (first, second) = tokio::join!(backend.resolve(&exact), backend.resolve(&prefix));
		first.unwrap();
		second.unwrap();
	}

	#[tokio::test]
	async fn picks_release_from_snapshot() {
		let metadata = PythonClient::client().snapshot_metadata().await;
		let downloads: BTreeMap<String, PythonDownloadMetadata> = serde_json::from_str(&metadata).unwrap();
		let releases: Vec<&PythonDownloadMetadata> = downloads
			.values()
			.filter(|release| release.name == "cpython" && release.arch.variant.is_none() && release.variant.is_none())
			.collect();
		let pick = |version: &str| _pick_release(releases.iter().copied(), &Version::parse(version)).map(PythonDownloadMetadata::version);
		// latest and prefixes skip the 3.16 prereleases and pick the highest stable
		assert_eq!(pick("latest").as_deref(), Some("3.15.2"));
		assert_eq!(pick("3").as_deref(), Some("3.15.2"));
		assert_eq!(pick("3.13").as_deref(), Some("3.13.18"));
		// a prefix matches whole components so 3.1 is not 3.13
		assert_eq!(pick("3.1"), None);
		// a minor with only prereleases picks nothing by prefix
		assert_eq!(pick("3.16"), None);
		// a full version is a prefix unless marked exact
		assert_eq!(pick("3.13.5").as_deref(), Some("3.13.5"));
		assert_eq!(pick("=3.13.5").as_deref(), Some("3.13.5"));
		// a prerelease installs only by exact version
		assert_eq!(pick("3.16.0a2").as_deref(), Some("3.16.0a2"));
		// a version missing from the metadata picks nothing
		assert_eq!(pick("3.99"), None);
	}
}

#[cfg(test)]
mod install_path_tests {
	use super::*;

	fn _lock(variant: PythonVariant, x86_64_level: PythonX86_64Level) -> PythonLock {
		PythonLock {
			identity: PythonIdentity {
				variant,
				x86_64_level,
				requested: Version::parse("3.14"),
			},
			version: "3.14.10".to_owned(),
			build: "20261124".to_owned(),
			assets: Vec::new(),
		}
	}

	#[test]
	fn maps_variants_and_levels_to_install_paths() {
		let expected = [
			(PythonVariant::Default, PythonX86_64Level::V1, "core_python/3.14.10+20261124"),
			(PythonVariant::Freethreaded, PythonX86_64Level::V1, "core_python/3.14.10+20261124+freethreaded"),
			(PythonVariant::Default, PythonX86_64Level::V3, "core_python/3.14.10+20261124+v3"),
			(PythonVariant::Freethreaded, PythonX86_64Level::V3, "core_python/3.14.10+20261124+freethreaded+v3"),
		];
		for (variant, x86_64_level, path) in expected {
			let actual = install_path(LockTarget::X86_64LinuxGnu, &_lock(variant, x86_64_level));
			assert_eq!(actual, PathBuf::from(path), "{variant:?} {x86_64_level:?}");
		}
	}
}
