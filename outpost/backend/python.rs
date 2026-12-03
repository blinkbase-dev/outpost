use std::collections::BTreeMap;
use std::path::PathBuf;
use std::str::FromStr;
use std::{env, fmt};

use reqwest::header::CONTENT_LENGTH;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use tokio::sync::OnceCell;

use super::_asset_selection::Target;
use super::_backend::ArchiveFormat;
use super::github::tag_component;
use crate::tools::archive::{PythonResolution, ToolResolution};
use crate::tools::tool_request::PythonRequest;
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

	pub(crate) async fn resolve(&self, req: &PythonRequest) -> Result<ToolResolution, PythonError> {
		let target = &self.client.options.target;
		if req.x86_64_level != PythonX86_64Level::V1 && target.arch != "x86_64" {
			return Err(PythonError::UnsupportedArch {
				arch: target.arch.to_owned(),
				x86_64_level: req.x86_64_level,
			});
		}
		if !req.x86_64_level.supported() {
			return Err(PythonError::UnsupportedCpu(req.x86_64_level));
		}
		let metadata: BTreeMap<String, PythonDownloadMetadata> = serde_json::from_str(self._metadata().await?)?;
		let variant = req.variant.to_string();
		let x86_64_level = req.x86_64_level.to_string();
		let releases: Vec<PythonDownloadMetadata> = metadata
			.into_values()
			.filter(|download| {
				download.name == "cpython"
					&& download.arch.variant.as_deref().unwrap_or("v1") == x86_64_level
					&& download.variant.as_deref().unwrap_or_default() == variant
			})
			.collect();
		let version = _pick_release(releases.iter(), &req.version)
			.ok_or_else(|| PythonError::NoMatchingVersion(req.version.to_string()))?
			.version();
		let Some(download) = releases
			.into_iter()
			.find(|download| download.version() == version && download.built_for(target))
		else {
			return Err(PythonError::UnsupportedPlatform {
				version,
				os: target.os.to_owned(),
				arch: target.arch.to_owned(),
				x86_64_level: req.x86_64_level,
			});
		};
		let size = self.client.size(&download.url).await?;
		let format = ArchiveFormat::from_name(&download.url).ok_or_else(|| PythonError::UnsupportedFormat(download.url.clone()))?;
		let sha256 = download.sha256.ok_or_else(|| PythonError::MissingChecksum(download.url.clone()))?;
		Ok(ToolResolution::Python(PythonResolution {
			version,
			build: download.build,
			url: download.url,
			size,
			format,
			sha256,
		}))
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
pub(crate) fn install_path(variant: PythonVariant, x86_64_level: PythonX86_64Level, version: &str, build: &str) -> PathBuf {
	let mut name = format!("{version}+{build}");
	if variant != PythonVariant::Default {
		name = format!("{name}+{variant}");
	}
	if x86_64_level != PythonX86_64Level::V1 {
		name = format!("{name}+{x86_64_level}");
	}
	PathBuf::from(format!("core_python/{}", tag_component(&name)))
}

// debug builds ship only full archives which keep the install beside build artifacts
pub(crate) fn search_paths(variant: PythonVariant) -> Vec<PathBuf> {
	match variant {
		PythonVariant::Debug | PythonVariant::FreethreadedDebug => vec![PathBuf::from("install")],
		PythonVariant::Default | PythonVariant::Freethreaded => vec![PathBuf::new()],
	}
}

// names a variant the way its config key does
pub(crate) fn full_name(variant: PythonVariant) -> String {
	match variant {
		PythonVariant::Default => "python".to_owned(),
		variant => format!("python+{variant}"),
	}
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

#[derive(Clone)]
pub(crate) struct PythonOptions {
	metadata_url: String,
	target: Target,
}

impl PythonOptions {
	pub(crate) fn from_process() -> Self {
		let metadata_url = env::var("OUTPOST_PYTHON_METADATA_URL")
			.map(|url| url.trim().to_owned())
			.ok()
			.filter(|url| !url.is_empty());
		match metadata_url {
			Some(metadata_url) => Self {
				metadata_url,
				..Self::default()
			},
			None => Self::default(),
		}
	}
}

impl Default for PythonOptions {
	fn default() -> Self {
		Self {
			// uv keeps the list of python-build-standalone downloads here
			metadata_url: "https://raw.githubusercontent.com/astral-sh/uv/main/crates/uv-python-managed/download-metadata.json".to_owned(),
			target: Target::current(),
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
		let response = self.http.get(&self.options.metadata_url).send().await?;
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
	fn version(&self) -> String {
		format!("{}.{}.{}{}", self.major, self.minor, self.patch, self.prerelease)
	}

	// the metadata names platforms the way python-build-standalone does
	fn built_for(&self, target: &Target) -> bool {
		let os = match target.os {
			"macos" => "darwin",
			os => os,
		};
		let arch = match target.arch {
			"x86" => "i686",
			arch => arch,
		};
		let libc = match target.libc {
			"gnu" | "musl" => target.libc,
			_ => "none",
		};
		self.os == os && self.arch.family == arch && self.libc == libc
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
	UnsupportedArch {
		arch: String,
		x86_64_level: PythonX86_64Level,
	},
	UnsupportedCpu(PythonX86_64Level),
	NoMatchingVersion(String),
	UnsupportedPlatform {
		version: String,
		os: String,
		arch: String,
		x86_64_level: PythonX86_64Level,
	},
	UnsupportedFormat(String),
	MissingChecksum(String),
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
			Self::Http(error) => write!(f, "python request failed: {error}"),
			Self::Parse(error) => write!(f, "python metadata parse failed: {error}"),
			Self::Status(status) => write!(f, "python request returned {status}"),
			Self::UnsupportedArch { arch, x86_64_level } => write!(f, "x86_64_level {x86_64_level} applies only to x86_64 and not {arch}"),
			Self::UnsupportedCpu(x86_64_level) => write!(f, "this cpu does not support x86_64 {x86_64_level} builds of python"),
			Self::NoMatchingVersion(version) => write!(f, "no python release found matching version '{version}'"),
			Self::UnsupportedPlatform {
				version,
				os,
				arch,
				x86_64_level: PythonX86_64Level::V1,
			} => write!(f, "no python {version} build for {os} {arch}"),
			Self::UnsupportedPlatform {
				version,
				os,
				arch,
				x86_64_level,
			} => write!(f, "no python {version} build for {os} {arch} {x86_64_level}"),
			Self::UnsupportedFormat(url) => write!(f, "python download '{url}' has an unsupported archive format"),
			Self::MissingChecksum(url) => write!(f, "python metadata has no checksum for '{url}'"),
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
			Self::UnsupportedArch { .. } => None,
			Self::UnsupportedCpu(_) => None,
			Self::NoMatchingVersion(_) => None,
			Self::UnsupportedPlatform { .. } => None,
			Self::UnsupportedFormat(_) => None,
			Self::MissingChecksum(_) => None,
			Self::MissingSize(_) => None,
		}
	}
}

#[cfg(test)]
mod tests {
	use wiremock::matchers::{method, path};
	use wiremock::{Mock, MockServer, ResponseTemplate};

	use super::*;
	use crate::backend::_fixtures::read_or_record;

	const RELEASES_URL: &str = "https://github.com/astral-sh/python-build-standalone/releases/download";

	fn http() -> Client {
		Client::builder().user_agent(concat!("outpost/", env!("CARGO_PKG_VERSION"))).build().unwrap()
	}

	fn _target(os: &'static str, arch: &'static str, libc: &'static str) -> Target {
		Target { os, arch, libc }
	}

	async fn _metadata() -> String {
		read_or_record("python_download_metadata.json", || async {
			let client = PythonClient::new(http(), PythonOptions::default());
			client.metadata().await
		})
		.await
	}

	#[tokio::test]
	async fn resolves_archive_from_snapshot() {
		let metadata = _metadata().await;
		let downloads: BTreeMap<String, PythonDownloadMetadata> = serde_json::from_str(&metadata).unwrap();
		let server = MockServer::start().await;
		// the archive urls point at the mock server so the size requests stay local
		Mock::given(method("GET"))
			.and(path("/download-metadata.json"))
			.respond_with(ResponseTemplate::new(200).set_body_string(metadata.replace(RELEASES_URL, &server.uri())))
			.mount(&server)
			.await;
		let request = PythonRequest {
			variant: PythonVariant::Default,
			version: Version::parse("3.14.10"),
			x86_64_level: PythonX86_64Level::V1,
			search_paths: search_paths(PythonVariant::Default),
		};
		let targets = [
			_target("linux", "x86_64", "gnu"),
			_target("linux", "x86_64", "musl"),
			_target("linux", "aarch64", "gnu"),
			_target("macos", "x86_64", ""),
			_target("macos", "aarch64", ""),
			_target("windows", "x86_64", "msvc"),
			_target("windows", "x86", "msvc"),
			_target("windows", "aarch64", "msvc"),
		];
		let expected = [
			("cpython-3.14.10-linux-x86_64-gnu", "x86_64-unknown-linux-gnu"),
			("cpython-3.14.10-linux-x86_64-musl", "x86_64-unknown-linux-musl"),
			("cpython-3.14.10-linux-aarch64-gnu", "aarch64-unknown-linux-gnu"),
			("cpython-3.14.10-darwin-x86_64-none", "x86_64-apple-darwin"),
			("cpython-3.14.10-darwin-aarch64-none", "aarch64-apple-darwin"),
			("cpython-3.14.10-windows-x86_64-none", "x86_64-pc-windows-msvc"),
			("cpython-3.14.10-windows-i686-none", "i686-pc-windows-msvc"),
			("cpython-3.14.10-windows-aarch64-none", "aarch64-pc-windows-msvc"),
		];
		for (target, (key, triple)) in targets.into_iter().zip(expected) {
			let archive_path = format!("/20261124/cpython-3.14.10%2B20261124-{triple}-install_only_stripped.tar.gz");
			// the size request must reach the selected archive
			Mock::given(method("HEAD"))
				.and(path(archive_path.as_str()))
				.respond_with(ResponseTemplate::new(200).insert_header("content-length", "1234"))
				.mount(&server)
				.await;
			let backend = PythonBackend::new(http(), PythonOptions {
				metadata_url: format!("{}/download-metadata.json", server.uri()),
				target: target.clone(),
			});
			let res = backend.resolve(&request).await.unwrap();
			assert_eq!(res.version(), "3.14.10", "{target:?}");
			assert!(matches!(&res, ToolResolution::Python(resolution) if resolution.build == "20261124"), "{target:?}");
			assert_eq!(res.url(), format!("{}{archive_path}", server.uri()), "{target:?}");
			assert_eq!(res.size(), 1234, "{target:?}");
			assert_eq!(res.format(), &ArchiveFormat::TarGz, "{target:?}");
			// the checksum comes from the entry for the selected platform
			assert_eq!(Some(res.checksum()), downloads[key].sha256.as_deref(), "{target:?}");
		}
		// python-build-standalone publishes no 32-bit linux build of 3.14
		let backend = PythonBackend::new(http(), PythonOptions {
			metadata_url: format!("{}/download-metadata.json", server.uri()),
			target: _target("linux", "x86", "gnu"),
		});
		let error = backend.resolve(&request).await.err().unwrap();
		assert!(matches!(error, PythonError::UnsupportedPlatform { .. }), "{error}");
	}

	#[tokio::test]
	async fn resolves_variant_from_snapshot() {
		let metadata = _metadata().await;
		let downloads: BTreeMap<String, PythonDownloadMetadata> = serde_json::from_str(&metadata).unwrap();
		let server = MockServer::start().await;
		Mock::given(method("GET"))
			.and(path("/download-metadata.json"))
			.respond_with(ResponseTemplate::new(200).set_body_string(metadata.replace(RELEASES_URL, &server.uri())))
			.mount(&server)
			.await;
		// archive paths come from the snapshot entry for each variant
		let archive_path = |key: &str| downloads[key].url.strip_prefix(RELEASES_URL).unwrap().to_owned();
		let freethreaded_key = "cpython-3.14.10+freethreaded-linux-x86_64-gnu";
		let freethreaded_path = archive_path(freethreaded_key);
		Mock::given(method("HEAD"))
			.and(path(freethreaded_path.as_str()))
			.respond_with(ResponseTemplate::new(200).insert_header("content-length", "1234"))
			.mount(&server)
			.await;
		let backend = PythonBackend::new(http(), PythonOptions {
			metadata_url: format!("{}/download-metadata.json", server.uri()),
			target: _target("linux", "x86_64", "gnu"),
		});
		let request = |variant| PythonRequest {
			variant,
			version: Version::parse("3.14.10"),
			x86_64_level: PythonX86_64Level::V1,
			search_paths: search_paths(variant),
		};
		// freethreaded ships an install only archive like the default build
		let res = backend.resolve(&request(PythonVariant::Freethreaded)).await.unwrap();
		assert_eq!(res.version(), "3.14.10");
		assert_eq!(res.url(), format!("{}{freethreaded_path}", server.uri()));
		assert_eq!(res.format(), &ArchiveFormat::TarGz);
		assert_eq!(Some(res.checksum()), downloads[freethreaded_key].sha256.as_deref());
		// debug builds ship only full archives
		let expected = [
			(PythonVariant::Debug, "cpython-3.14.10+debug-linux-x86_64-gnu"),
			(PythonVariant::FreethreadedDebug, "cpython-3.14.10+freethreaded+debug-linux-x86_64-gnu"),
		];
		for (variant, key) in expected {
			let debug_path = archive_path(key);
			Mock::given(method("HEAD"))
				.and(path(debug_path.as_str()))
				.respond_with(ResponseTemplate::new(200).insert_header("content-length", "1234"))
				.mount(&server)
				.await;
			let res = backend.resolve(&request(variant)).await.unwrap();
			assert_eq!(res.url(), format!("{}{debug_path}", server.uri()), "{variant:?}");
			assert_eq!(res.format(), &ArchiveFormat::TarZst, "{variant:?}");
			assert_eq!(Some(res.checksum()), downloads[key].sha256.as_deref(), "{variant:?}");
		}
	}

	// resolve checks the host cpu for the level so the test needs an x86_64 host
	#[cfg(target_arch = "x86_64")]
	#[tokio::test]
	async fn resolves_x86_64_level_from_snapshot() {
		let metadata = _metadata().await;
		let downloads: BTreeMap<String, PythonDownloadMetadata> = serde_json::from_str(&metadata).unwrap();
		let server = MockServer::start().await;
		Mock::given(method("GET"))
			.and(path("/download-metadata.json"))
			.respond_with(ResponseTemplate::new(200).set_body_string(metadata.replace(RELEASES_URL, &server.uri())))
			.mount(&server)
			.await;
		let key = "cpython-3.14.10-linux-x86_64_v2-gnu";
		let archive_path = downloads[key].url.strip_prefix(RELEASES_URL).unwrap().to_owned();
		Mock::given(method("HEAD"))
			.and(path(archive_path.as_str()))
			.respond_with(ResponseTemplate::new(200).insert_header("content-length", "1234"))
			.mount(&server)
			.await;
		let request = PythonRequest {
			variant: PythonVariant::Default,
			version: Version::parse("3.14.10"),
			x86_64_level: PythonX86_64Level::V2,
			search_paths: search_paths(PythonVariant::Default),
		};
		let backend = PythonBackend::new(http(), PythonOptions {
			metadata_url: format!("{}/download-metadata.json", server.uri()),
			target: _target("linux", "x86_64", "gnu"),
		});
		let res = backend.resolve(&request).await.unwrap();
		assert_eq!(res.version(), "3.14.10");
		assert_eq!(res.url(), format!("{}{archive_path}", server.uri()));
		assert_eq!(res.format(), &ArchiveFormat::TarGz);
		assert_eq!(Some(res.checksum()), downloads[key].sha256.as_deref());
		// other architectures fail before fetching the metadata
		let backend = PythonBackend::new(http(), PythonOptions {
			metadata_url: String::new(),
			target: _target("linux", "aarch64", "gnu"),
		});
		let error = backend.resolve(&request).await.err().unwrap();
		assert!(matches!(error, PythonError::UnsupportedArch { .. }), "{error}");
	}

	#[tokio::test]
	async fn fetches_metadata_once() {
		let metadata = _metadata().await;
		let server = MockServer::start().await;
		// the server fails the test on drop unless the metadata was fetched exactly once
		Mock::given(method("GET"))
			.and(path("/download-metadata.json"))
			.respond_with(ResponseTemplate::new(200).set_body_string(metadata.replace(RELEASES_URL, &server.uri())))
			.expect(1)
			.mount(&server)
			.await;
		Mock::given(method("HEAD"))
			.respond_with(ResponseTemplate::new(200).insert_header("content-length", "1234"))
			.mount(&server)
			.await;
		let backend = PythonBackend::new(http(), PythonOptions {
			metadata_url: format!("{}/download-metadata.json", server.uri()),
			target: _target("linux", "x86_64", "gnu"),
		});
		let request = |version| PythonRequest {
			variant: PythonVariant::Default,
			version: Version::parse(version),
			x86_64_level: PythonX86_64Level::V1,
			search_paths: search_paths(PythonVariant::Default),
		};
		let (exact, prefix) = (request("3.14.10"), request("3.13"));
		// install resolves requests concurrently so both wait on one download
		let (first, second) = tokio::join!(backend.resolve(&exact), backend.resolve(&prefix));
		first.unwrap();
		second.unwrap();
	}

	#[tokio::test]
	async fn picks_release_from_snapshot() {
		let metadata = _metadata().await;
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

	#[test]
	fn maps_variants_and_levels_to_install_paths() {
		let expected = [
			(PythonVariant::Default, PythonX86_64Level::V1, "core_python/3.14.10+20261124"),
			(PythonVariant::Freethreaded, PythonX86_64Level::V1, "core_python/3.14.10+20261124+freethreaded"),
			(PythonVariant::Default, PythonX86_64Level::V3, "core_python/3.14.10+20261124+v3"),
			(PythonVariant::Freethreaded, PythonX86_64Level::V3, "core_python/3.14.10+20261124+freethreaded+v3"),
		];
		for (variant, x86_64_level, path) in expected {
			let actual = install_path(variant, x86_64_level, "3.14.10", "20261124");
			assert_eq!(actual, PathBuf::from(path), "{variant:?} {x86_64_level:?}");
		}
	}
}
