use std::path::PathBuf;
use std::sync::OnceLock;
use std::{env, fmt};

use regex::regex;
use reqwest::{Client, StatusCode, Url};
use serde::{Deserialize, Serialize};
use tokio::sync::OnceCell;

use super::_asset_selection::Target;
use super::_backend::ArchiveFormat;
use super::github::tag_component;
use crate::tools::lock::{self, JavaAsset, JavaLock, LockTarget};
use crate::tools::tool_spec::JavaIdentity;
use crate::tools::version::Version;

pub(crate) struct JavaBackend {
	http: Client,
	temurin_options: TemurinOptions,
	temurin: OnceLock<TemurinBackend>, // each distribution builds its backend on first use
}

impl JavaBackend {
	pub(crate) fn new(http: Client, temurin_options: TemurinOptions) -> Self {
		Self {
			http,
			temurin_options,
			temurin: OnceLock::new(),
		}
	}

	pub(crate) async fn resolve(&self, identity: &JavaIdentity) -> Result<JavaLock, JavaError> {
		match identity.distribution {
			JavaDistribution::Temurin => self._temurin().resolve(identity).await,
		}
	}

	fn _temurin(&self) -> &TemurinBackend {
		self
			.temurin
			.get_or_init(|| TemurinBackend::new(self.http.clone(), self.temurin_options.clone()))
	}
}

struct TemurinBackend {
	client: TemurinClient,
	available_releases: OnceCell<String>, // requests in one install share a single release list download
}

impl TemurinBackend {
	fn new(http: Client, options: TemurinOptions) -> Self {
		Self {
			client: TemurinClient::new(http, options),
			available_releases: OnceCell::new(),
		}
	}

	async fn resolve(&self, identity: &JavaIdentity) -> Result<JavaLock, JavaError> {
		let release = match &identity.requested {
			Version::Latest => {
				let available: TemurinAvailableReleases = serde_json::from_str(self._available_releases().await?)?;
				match self.client.feature_releases(available.most_recent_feature_release, 0, 1).await? {
					Some(body) => serde_json::from_str::<Vec<TemurinRelease>>(&body)?.into_iter().next(),
					None => None,
				}
			}
			// releases come newest first so the first match is the highest
			Version::Prefix(prefix) => {
				let mut page = 0;
				loop {
					let releases: Vec<TemurinRelease> = match self.client.feature_releases(prefix.parts()[0], page, 20).await? {
						Some(body) => serde_json::from_str(&body)?,
						None => break None,
					};
					let last = releases.len() < 20 || page == 9; // a page is capped at 20 releases and the search at 10 pages
					if let Some(release) = releases.into_iter().find(|release| release.version_data.parts().starts_with(prefix.parts())) {
						break Some(release);
					}
					if last {
						break None;
					}
					page += 1;
				}
			}
			Version::Exact(exact) => match self.client.release_name(&_release_name(exact)).await? {
				Some(body) => Some(serde_json::from_str(&body)?),
				None => None,
			},
			Version::Native(_) => unreachable!("this backend never parses native versions"),
		};
		let release = release.ok_or_else(|| JavaError::NoMatchingVersion(identity.requested.to_string()))?;
		// strips jdk- from jdk-21.0.13.1+2 and jdk from jdk8u514-b01
		let version = release.release_name.strip_prefix("jdk").unwrap_or(&release.release_name);
		let version = version.strip_prefix('-').unwrap_or(version).to_owned();
		// a release lists every platform it publishes a build for, and a target without one is skipped
		let assets = lock::select_assets(
			&LockTarget::ALL,
			|target| {
				let platform = TemurinPlatform::from_lock_target(target);
				let binary = release
					.binaries
					.iter()
					.find(|binary| binary.os == platform.os && binary.architecture == platform.arch)?;
				let format = ArchiveFormat::from_name(&binary.package.name)?;
				Some(JavaAsset {
					targets: vec![target],
					url: binary.package.link.clone(),
					size: binary.package.size,
					format,
					integrity: format!("sha256:{}", binary.package.checksum),
				})
			},
			|asset| (asset.url.as_str(), &mut asset.targets),
		);
		if assets.is_empty() {
			return Err(JavaError::NoAsset(version));
		}
		Ok(JavaLock {
			identity: identity.clone(),
			version,
			assets,
		})
	}

	async fn _available_releases(&self) -> Result<&str, JavaError> {
		self
			.available_releases
			.get_or_try_init(|| self.client.available_releases())
			.await
			.map(String::as_str)
	}
}

// java 8 and older name releases like jdk8u514-b01 while newer ones use jdk-21.0.13.1+2
fn _release_name(version: &str) -> String {
	if regex!(r"^[0-9]+u").is_match(version) {
		format!("jdk{version}")
	} else {
		format!("jdk-{version}")
	}
}

pub(crate) fn install_path(distribution: JavaDistribution, version: &str) -> PathBuf {
	PathBuf::from("core_java").join(tag_component(&format!("{distribution}-{version}")))
}

// the mac archive keeps the jdk in contents/home and the install stops at contents
pub(crate) fn search_paths() -> Vec<PathBuf> {
	match Target::current().os {
		"macos" => vec![PathBuf::from("Home")],
		_ => vec![PathBuf::new()],
	}
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum JavaDistribution {
	Temurin,
}

impl JavaDistribution {
	// the lane keeps its separator as in temurin-
	pub(crate) fn from_lane(lane: &str) -> Option<Self> {
		match lane.strip_suffix(['_', '@', '/', '-'])? {
			"temurin" => Some(Self::Temurin),
			_ => None,
		}
	}
}

impl fmt::Display for JavaDistribution {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(match self {
			Self::Temurin => "temurin",
		})
	}
}

// maps the target to the os and arch names temurin uses so linux musl becomes alpine-linux
struct TemurinPlatform {
	os: &'static str,
	arch: &'static str,
}

impl TemurinPlatform {
	fn from_lock_target(target: LockTarget) -> Self {
		let (os, arch) = match target {
			LockTarget::X86_64LinuxGnu => ("linux", "x64"),
			LockTarget::Aarch64LinuxGnu => ("linux", "aarch64"),
			LockTarget::X86_64LinuxMusl => ("alpine-linux", "x64"),
			LockTarget::Aarch64LinuxMusl => ("alpine-linux", "aarch64"),
			LockTarget::X86_64Macos => ("mac", "x64"),
			LockTarget::Aarch64Macos => ("mac", "aarch64"),
			LockTarget::X86_64WindowsMsvc => ("windows", "x64"),
			LockTarget::Aarch64WindowsMsvc => ("windows", "aarch64"),
		};
		Self { os, arch }
	}
}

#[derive(Clone)]
pub(crate) struct TemurinOptions {
	api_url: Url,
	download_url: Url,
}

impl TemurinOptions {
	pub(crate) fn from_process() -> Result<Self, JavaError> {
		let mut options = Self::default();
		for (key, option) in [
			("OUTPOST_TEMURIN_API_URL", &mut options.api_url),
			("OUTPOST_TEMURIN_DOWNLOAD_URL", &mut options.download_url),
		] {
			let Some(url) = env::var(key).ok().filter(|url| !url.trim().is_empty()) else {
				continue;
			};
			*option = Url::parse(&url)
				.ok()
				.filter(|url| !url.cannot_be_a_base())
				.ok_or(JavaError::InvalidUrl { key, url })?;
		}
		Ok(options)
	}

	pub(crate) fn asset_url_prefix(&self, version: &str) -> Url {
		let major = version.split(|c: char| !c.is_ascii_digit()).next().unwrap_or_default();
		let repo = format!("temurin{major}-binaries");
		let mut url = self.download_url.clone();
		let segments = [repo.as_str(), "releases", "download", &_release_name(version), ""];
		url.path_segments_mut().expect("download_url allows a path").pop_if_empty().extend(segments);
		url
	}
}

impl Default for TemurinOptions {
	fn default() -> Self {
		Self {
			api_url: Url::parse("https://api.adoptium.net").expect("default url is valid"),
			download_url: Url::parse("https://github.com/adoptium").expect("default url is valid"),
		}
	}
}

struct TemurinClient {
	http: Client,
	options: TemurinOptions,
}

impl TemurinClient {
	fn new(http: Client, options: TemurinOptions) -> Self {
		Self { http, options }
	}

	fn available_releases_url(&self) -> Url {
		let mut url = self.options.api_url.clone();
		url
			.path_segments_mut()
			.expect("api_url allows a path")
			.pop_if_empty()
			.extend(["v3", "info", "available_releases"]);
		url
	}

	// every platform is listed so one release locks all targets
	fn feature_releases_url(&self, major: u64) -> Url {
		let mut url = self.options.api_url.clone();
		url
			.path_segments_mut()
			.expect("api_url allows a path")
			.pop_if_empty()
			.extend(["v3", "assets", "feature_releases", &major.to_string(), "ga"]);
		url.query_pairs_mut().append_pair("image_type", "jdk").append_pair("jvm_impl", "hotspot");
		url
	}

	fn release_name_url(&self, release_name: &str) -> Url {
		let mut url = self.options.api_url.clone();
		url
			.path_segments_mut()
			.expect("api_url allows a path")
			.pop_if_empty()
			.extend(["v3", "assets", "release_name", "eclipse", release_name]);
		url.query_pairs_mut().append_pair("image_type", "jdk").append_pair("jvm_impl", "hotspot");
		url
	}

	async fn available_releases(&self) -> Result<String, JavaError> {
		self._get(self.available_releases_url()).await?.ok_or(JavaError::Status(StatusCode::NOT_FOUND))
	}

	async fn feature_releases(&self, major: u64, page: usize, page_size: usize) -> Result<Option<String>, JavaError> {
		let mut url = self.feature_releases_url(major);
		url
			.query_pairs_mut()
			.append_pair("page", &page.to_string())
			.append_pair("page_size", &page_size.to_string());
		self._get(url).await
	}

	async fn release_name(&self, release_name: &str) -> Result<Option<String>, JavaError> {
		self._get(self.release_name_url(release_name)).await
	}

	// the api answers 404 when no release matches
	async fn _get(&self, url: Url) -> Result<Option<String>, JavaError> {
		let response = self.http.get(url).send().await?;
		let status = response.status();
		if status == StatusCode::NOT_FOUND {
			return Ok(None);
		}
		if !status.is_success() {
			return Err(JavaError::Status(status));
		}
		Ok(Some(response.text().await?))
	}
}

#[cfg(test)]
mod client_fixtures {
	use wiremock::matchers::{method, path, query_param};
	use wiremock::{Mock, ResponseTemplate};

	use super::*;
	use crate::backend::_fixtures::{http, read_or_record};

	impl TemurinClient {
		pub(super) fn client() -> Self {
			Self::new(http(), TemurinOptions::default())
		}

		pub(super) async fn snapshot_available_releases(&self) -> String {
			let name = "temurin_available_releases.json";
			read_or_record(name, || self.available_releases()).await
		}

		pub(super) fn mock_available_releases(&self, response: ResponseTemplate) -> Mock {
			Mock::given(method("GET"))
				.and(path(self.available_releases_url().path()))
				.respond_with(response)
		}

		pub(super) async fn snapshot_feature_releases(&self, major: u64, page: usize, page_size: usize) -> String {
			let name = format!("temurin_feature_releases_{major}_{page}_{page_size}.json");
			read_or_record(&name, || async {
				let body = self.feature_releases(major, page, page_size).await?;
				body.ok_or(JavaError::Status(StatusCode::NOT_FOUND))
			})
			.await
		}

		pub(super) fn mock_feature_releases(&self, major: u64, page: usize, page_size: usize, response: ResponseTemplate) -> Mock {
			Mock::given(method("GET"))
				.and(path(self.feature_releases_url(major).path()))
				.and(query_param("page", page.to_string()))
				.and(query_param("page_size", page_size.to_string()))
				.respond_with(response)
		}

		pub(super) async fn snapshot_release_name(&self, release_name: &str) -> String {
			let name = format!("temurin_{release_name}.json");
			read_or_record(&name, || async {
				let body = self.release_name(release_name).await?;
				body.ok_or(JavaError::Status(StatusCode::NOT_FOUND))
			})
			.await
		}

		pub(super) fn mock_release_name(&self, release_name: &str, response: ResponseTemplate) -> Mock {
			Mock::given(method("GET"))
				.and(path(self.release_name_url(release_name).path()))
				.respond_with(response)
		}
	}
}

#[derive(Deserialize)]
struct TemurinAvailableReleases {
	most_recent_feature_release: u64,
}

// one release of the feature releases endpoint, holding a binary for each platform it publishes
#[derive(Deserialize)]
struct TemurinRelease {
	release_name: String,
	binaries: Vec<TemurinBinary>,
	version_data: TemurinVersionData,
}

#[derive(Deserialize)]
struct TemurinBinary {
	os: String,
	architecture: String,
	package: TemurinPackage,
}

#[derive(Deserialize)]
struct TemurinPackage {
	name: String,
	link: String,
	checksum: String,
	size: u64,
}

#[derive(Deserialize)]
struct TemurinVersionData {
	major: u64,
	minor: u64,
	security: u64,
	patch: Option<u64>, // respins such as 21.0.13.1 add a fourth part
}

impl TemurinVersionData {
	fn parts(&self) -> Vec<u64> {
		[self.major, self.minor, self.security].into_iter().chain(self.patch).collect()
	}
}

#[derive(Debug)]
pub(crate) enum JavaError {
	Http(reqwest::Error),
	Parse(serde_json::Error),
	Status(StatusCode),
	InvalidUrl { key: &'static str, url: String },
	NoMatchingVersion(String),
	NoAsset(String),
}

impl From<reqwest::Error> for JavaError {
	fn from(error: reqwest::Error) -> Self {
		Self::Http(error)
	}
}

impl From<serde_json::Error> for JavaError {
	fn from(error: serde_json::Error) -> Self {
		Self::Parse(error)
	}
}

impl fmt::Display for JavaError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Http(error) => write!(f, "java request failed:\n{error}"),
			Self::Parse(error) => write!(f, "java release parse failed:\n{error}"),
			Self::Status(status) => write!(f, "java api returned {status}"),
			Self::InvalidUrl { key, url } => write!(f, "invalid url '{url}' in {key}"),
			Self::NoMatchingVersion(version) => write!(f, "no java release found matching version '{version}'"),
			Self::NoAsset(version) => write!(f, "no java {version} build for any supported platform"),
		}
	}
}

impl std::error::Error for JavaError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		match self {
			Self::Http(error) => Some(error),
			Self::Parse(error) => Some(error),
			Self::Status(_) => None,
			Self::InvalidUrl { .. } => None,
			Self::NoMatchingVersion(_) => None,
			Self::NoAsset(_) => None,
		}
	}
}

#[cfg(test)]
mod temurin_tests {
	use wiremock::{MockServer, ResponseTemplate};

	use super::*;
	use crate::backend::_fixtures::http;

	fn _backend(server: &MockServer) -> JavaBackend {
		JavaBackend::new(http(), TemurinOptions {
			api_url: server.uri().parse().unwrap(),
			..TemurinOptions::default()
		})
	}

	fn _identity(version: &str) -> JavaIdentity {
		JavaIdentity {
			distribution: JavaDistribution::Temurin,
			requested: Version::parse(version),
		}
	}

	#[tokio::test]
	async fn resolves_latest_from_snapshot() {
		let server = MockServer::start().await;
		let temurin = TemurinClient::client();
		let available = temurin.snapshot_available_releases().await;
		let major = serde_json::from_str::<TemurinAvailableReleases>(&available)
			.unwrap()
			.most_recent_feature_release;
		let response = ResponseTemplate::new(200).set_body_string(available);
		temurin.mock_available_releases(response).mount(&server).await;
		// only the newest release of the most recent feature release is fetched
		let latest = temurin.snapshot_feature_releases(major, 0, 1).await;
		let response = ResponseTemplate::new(200).set_body_string(&latest);
		temurin.mock_feature_releases(major, 0, 1, response).mount(&server).await;
		let res = _backend(&server).resolve(&_identity("latest")).await.unwrap();
		let releases: Vec<TemurinRelease> = serde_json::from_str(&latest).unwrap();
		assert_eq!(res.version, "27.0.1.1+4");
		// jdk 27 has no x86_64 macos or aarch64 windows build
		let targets = [
			LockTarget::X86_64LinuxGnu,
			LockTarget::Aarch64LinuxGnu,
			LockTarget::X86_64LinuxMusl,
			LockTarget::Aarch64LinuxMusl,
			LockTarget::Aarch64Macos,
			LockTarget::X86_64WindowsMsvc,
		];
		for target in targets {
			let platform = TemurinPlatform::from_lock_target(target);
			let package = &releases[0]
				.binaries
				.iter()
				.find(|binary| binary.os == platform.os && binary.architecture == platform.arch)
				.unwrap()
				.package;
			let asset = res.assets.iter().find(|asset| asset.targets.contains(&target)).unwrap();
			assert_eq!(asset.url, package.link, "{target:?}");
			assert_eq!(asset.size, package.size, "{target:?}");
			assert_eq!(asset.format, ArchiveFormat::from_name(&package.name).unwrap(), "{target:?}");
			assert_eq!(asset.integrity.strip_prefix("sha256:"), Some(package.checksum.as_str()), "{target:?}");
		}
	}

	#[tokio::test]
	async fn resolves_prefixes_from_snapshot() {
		let server = MockServer::start().await;
		let temurin = TemurinClient::client();
		let releases = temurin.snapshot_feature_releases(21, 0, 20).await;
		let response = ResponseTemplate::new(200).set_body_string(releases);
		temurin.mock_feature_releases(21, 0, 20, response).mount(&server).await;
		let backend = _backend(&server);
		let expected = [
			("21", "21.0.13.1+2"),
			("21.0", "21.0.13.1+2"),
			("21.0.12", "21.0.12.1+1"), // a respin counts under its security release
			("21.0.1", "21.0.1+12"),    // whole components so 21.0.1 is not 21.0.13
			("21.0.0", "21+35"),
		];
		for (version, release) in expected {
			let res = backend.resolve(&_identity(version)).await.unwrap();
			assert_eq!(res.version, release, "{version}");
		}
		// a prefix missing from the releases or an unknown feature release finds nothing
		for version in ["21.0.99", "99"] {
			let error = backend.resolve(&_identity(version)).await.err().unwrap();
			assert!(matches!(error, JavaError::NoMatchingVersion(_)), "{version}:\n{error}");
		}
	}

	#[tokio::test]
	async fn resolves_exact_from_snapshot() {
		let server = MockServer::start().await;
		let temurin = TemurinClient::client();
		let release = temurin.snapshot_release_name("jdk-21.0.13.1+2").await;
		let response = ResponseTemplate::new(200).set_body_string(release);
		temurin.mock_release_name("jdk-21.0.13.1+2", response).mount(&server).await;
		let backend = _backend(&server);
		let res = backend.resolve(&_identity("=21.0.13.1+2")).await.unwrap();
		let url = "https://github.com/adoptium/temurin21-binaries/releases/download/jdk-21.0.13.1%2B2/OpenJDK21U-jdk_x64_linux_hotspot_21.0.13.1_2.tar.gz";
		let asset = res.assets.iter().find(|asset| asset.targets.contains(&LockTarget::X86_64LinuxGnu)).unwrap();
		assert_eq!(res.version, "21.0.13.1+2");
		assert_eq!(asset.url, url);
		assert_eq!(asset.size, 207869899);
		assert_eq!(asset.format, ArchiveFormat::TarGz);
		assert_eq!(asset.integrity, "sha256:bb8a93f9ae6e7a693b2b721e85dbeff26ae1a77447985a8d7afcdd9c7cf6222e");
		// the api answers 404 for an unknown release name
		let error = backend.resolve(&_identity("=21.0.99+1")).await.err().unwrap();
		assert!(matches!(error, JavaError::NoMatchingVersion(_)), "{error}");
	}

	#[tokio::test]
	async fn fetches_available_releases_once() {
		let server = MockServer::start().await;
		let temurin = TemurinClient::client();
		let available = temurin.snapshot_available_releases().await;
		let major = serde_json::from_str::<TemurinAvailableReleases>(&available)
			.unwrap()
			.most_recent_feature_release;
		// the server fails the test on drop unless the release list was fetched exactly once
		let response = ResponseTemplate::new(200).set_body_string(available);
		temurin.mock_available_releases(response).expect(1).mount(&server).await;
		let latest = temurin.snapshot_feature_releases(major, 0, 1).await;
		let response = ResponseTemplate::new(200).set_body_string(latest);
		temurin.mock_feature_releases(major, 0, 1, response).mount(&server).await;
		let backend = _backend(&server);
		let identity = _identity("latest");
		// install resolves requests concurrently so both wait on one download
		let (first, second) = tokio::join!(backend.resolve(&identity), backend.resolve(&identity));
		first.unwrap();
		second.unwrap();
	}
}

#[cfg(test)]
mod temurin_unit_tests {
	use super::*;

	#[test]
	fn names_releases_by_version() {
		// java 8 drops the dash before the version
		assert_eq!(_release_name("8u514-b01"), "jdk8u514-b01");
		assert_eq!(_release_name("21.0.13.1+2"), "jdk-21.0.13.1+2");
		assert_eq!(_release_name("25+36"), "jdk-25+36");
	}

	#[test]
	fn maps_targets_to_temurin_platforms() {
		let expected = [
			("linux", "x64"),
			("linux", "aarch64"),
			("alpine-linux", "x64"),
			("alpine-linux", "aarch64"),
			("mac", "x64"),
			("mac", "aarch64"),
			("windows", "x64"),
			("windows", "aarch64"),
		];
		for (target, expected) in LockTarget::ALL.into_iter().zip(expected) {
			let platform = TemurinPlatform::from_lock_target(target);
			assert_eq!((platform.os, platform.arch), expected, "{target:?}");
		}
	}

	#[test]
	fn parses_distribution_lanes() {
		for lane in ["temurin_", "temurin@", "temurin/", "temurin-"] {
			assert_eq!(JavaDistribution::from_lane(lane), Some(JavaDistribution::Temurin), "{lane}");
		}
		// the lane keeps its separator so a bare name is not a lane
		for lane in ["", "temurin", "openjdk-"] {
			assert_eq!(JavaDistribution::from_lane(lane), None, "{lane}");
		}
	}
}
