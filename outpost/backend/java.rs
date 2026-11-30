use std::path::PathBuf;
use std::sync::OnceLock;
use std::{env, fmt};

use regex::regex;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use tokio::sync::OnceCell;

use super::_asset_selection::Target;
use super::_backend::ArchiveFormat;
use super::github::tag_component;
use crate::tools::archive::{JavaResolution, ToolResolution};
use crate::tools::tool_request::JavaRequest;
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

	pub(crate) async fn resolve(&self, req: &JavaRequest) -> Result<ToolResolution, JavaError> {
		match req.distribution {
			JavaDistribution::Temurin => self._temurin().resolve(&req.version).await,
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

	async fn resolve(&self, version: &Version) -> Result<ToolResolution, JavaError> {
		let target = &self.client.options.target;
		let unsupported = |version: String| JavaError::UnsupportedPlatform {
			version,
			os: target.os.to_owned(),
			arch: target.arch.to_owned(),
		};
		let platform = TemurinPlatform::from_target(target).ok_or_else(|| unsupported(version.to_string()))?;
		let release = match version {
			Version::Latest => {
				let available: TemurinAvailableReleases = serde_json::from_str(self._available_releases().await?)?;
				match self.client.feature_releases(&platform, available.most_recent_feature_release, 0, 1).await? {
					Some(body) => serde_json::from_str::<Vec<TemurinRelease>>(&body)?.into_iter().next(),
					None => None,
				}
			}
			// releases come newest first so the first match is the highest
			Version::Prefix(prefix) => {
				let mut page = 0;
				loop {
					let releases: Vec<TemurinRelease> = match self.client.feature_releases(&platform, prefix.parts()[0], page, 20).await? {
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
			Version::Exact(exact) => match self.client.release_name(&platform, &_release_name(exact)).await? {
				Some(body) => Some(serde_json::from_str(&body)?),
				None => None,
			},
		};
		let release = release.ok_or_else(|| JavaError::NoMatchingVersion(version.to_string()))?;
		// strips jdk- from jdk-21.0.13.1+2 and jdk from jdk8u514-b01
		let version = release.release_name.strip_prefix("jdk").unwrap_or(&release.release_name);
		let version = version.strip_prefix('-').unwrap_or(version).to_owned();
		let Some(TemurinBinary { package }) = release.binaries.into_iter().next() else {
			return Err(unsupported(version));
		};
		let format = ArchiveFormat::from_name(&package.name).ok_or_else(|| JavaError::UnsupportedFormat(package.link.clone()))?;
		Ok(ToolResolution::Java(JavaResolution {
			version,
			url: package.link,
			size: package.size,
			format,
			sha256: package.checksum,
		}))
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

pub(crate) fn install_path(version: &str, distribution: JavaDistribution) -> PathBuf {
	PathBuf::from(format!("core_java/{}", tag_component(&format!("{distribution}-{version}"))))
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
	fn from_target(target: &Target) -> Option<Self> {
		let os = match (target.os, target.libc) {
			("linux", "musl") => "alpine-linux",
			("linux", _) => "linux",
			("macos", _) => "mac",
			("windows", _) => "windows",
			_ => return None,
		};
		let arch = match (target.os, target.arch) {
			(_, "x86_64") => "x64",
			(_, "aarch64") => "aarch64",
			("windows", "x86") => "x32",
			_ => return None,
		};
		Some(Self { os, arch })
	}
}

#[derive(Clone)]
pub(crate) struct TemurinOptions {
	api_url: String,
	target: Target,
}

impl TemurinOptions {
	pub(crate) fn from_process() -> Self {
		let api_url = env::var("OUTPOST_TEMURIN_API_URL")
			.map(|url| url.trim().trim_end_matches('/').to_owned())
			.ok()
			.filter(|url| !url.is_empty());
		match api_url {
			Some(api_url) => Self { api_url, ..Self::default() },
			None => Self::default(),
		}
	}
}

impl Default for TemurinOptions {
	fn default() -> Self {
		Self {
			api_url: "https://api.adoptium.net".to_owned(),
			target: Target::current(),
		}
	}
}

struct TemurinClient {
	http: Client,
	options: TemurinOptions,
}

impl TemurinClient {
	fn available_releases_path() -> &'static str {
		"/v3/info/available_releases"
	}

	fn feature_releases_path(major: u64) -> String {
		format!("/v3/assets/feature_releases/{major}/ga")
	}

	fn release_name_path(release_name: &str) -> String {
		format!("/v3/assets/release_name/eclipse/{release_name}")
	}

	fn platform_query(platform: &TemurinPlatform) -> String {
		format!("os={}&architecture={}&image_type=jdk&jvm_impl=hotspot", platform.os, platform.arch)
	}

	fn new(http: Client, options: TemurinOptions) -> Self {
		Self { http, options }
	}

	async fn available_releases(&self) -> Result<String, JavaError> {
		self
			._get(Self::available_releases_path())
			.await?
			.ok_or(JavaError::Status(StatusCode::NOT_FOUND))
	}

	async fn feature_releases(&self, platform: &TemurinPlatform, major: u64, page: usize, page_size: usize) -> Result<Option<String>, JavaError> {
		let path = Self::feature_releases_path(major);
		let query = Self::platform_query(platform);
		self._get(&format!("{path}?{query}&page={page}&page_size={page_size}")).await
	}

	async fn release_name(&self, platform: &TemurinPlatform, release_name: &str) -> Result<Option<String>, JavaError> {
		let path = Self::release_name_path(release_name);
		let query = Self::platform_query(platform);
		self._get(&format!("{path}?{query}")).await
	}

	// the api answers 404 when no release matches
	async fn _get(&self, path: &str) -> Result<Option<String>, JavaError> {
		let url = format!("{}{path}", self.options.api_url);
		let response = self.http.get(&url).send().await?;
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

#[derive(Deserialize)]
struct TemurinAvailableReleases {
	most_recent_feature_release: u64,
}

// one release of the feature releases endpoint, holding only binaries for the queried platform
#[derive(Deserialize)]
struct TemurinRelease {
	release_name: String,
	binaries: Vec<TemurinBinary>,
	version_data: TemurinVersionData,
}

#[derive(Deserialize)]
struct TemurinBinary {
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
	NoMatchingVersion(String),
	UnsupportedPlatform { version: String, os: String, arch: String },
	UnsupportedFormat(String),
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
			Self::Http(error) => write!(f, "java request failed: {error}"),
			Self::Parse(error) => write!(f, "java release parse failed: {error}"),
			Self::Status(status) => write!(f, "java api returned {status}"),
			Self::NoMatchingVersion(version) => write!(f, "no java release found matching version '{version}'"),
			Self::UnsupportedPlatform { version, os, arch } => write!(f, "no java {version} build for {os} {arch}"),
			Self::UnsupportedFormat(url) => write!(f, "java download '{url}' has an unsupported archive format"),
		}
	}
}

impl std::error::Error for JavaError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		match self {
			Self::Http(error) => Some(error),
			Self::Parse(error) => Some(error),
			Self::Status(_) => None,
			Self::NoMatchingVersion(_) => None,
			Self::UnsupportedPlatform { .. } => None,
			Self::UnsupportedFormat(_) => None,
		}
	}
}

#[cfg(test)]
mod temurin_tests {
	use wiremock::matchers::{method, path, query_param};
	use wiremock::{Mock, MockServer, ResponseTemplate};

	use super::*;
	use crate::backend::_fixtures::read_or_record;

	fn http() -> Client {
		Client::builder().user_agent(concat!("outpost/", env!("CARGO_PKG_VERSION"))).build().unwrap()
	}

	fn _target(os: &'static str, arch: &'static str, libc: &'static str) -> Target {
		Target { os, arch, libc }
	}

	fn _backend(server: &MockServer) -> JavaBackend {
		JavaBackend::new(http(), TemurinOptions {
			api_url: server.uri(),
			target: _target("linux", "x86_64", "gnu"),
		})
	}

	fn _request(version: &str) -> JavaRequest {
		JavaRequest {
			distribution: JavaDistribution::Temurin,
			version: Version::parse(version),
			search_paths: search_paths(),
		}
	}

	async fn _available_releases() -> String {
		read_or_record("temurin_available_releases.json", || async {
			TemurinClient::new(http(), TemurinOptions::default()).available_releases().await
		})
		.await
	}

	async fn _latest_releases() -> String {
		read_or_record("temurin_latest_linux_x64.json", || async {
			// snapshots are recorded for linux x64 since temurin answers per platform
			let client = TemurinClient::new(http(), TemurinOptions::default());
			let platform = TemurinPlatform { os: "linux", arch: "x64" };
			let available: TemurinAvailableReleases = serde_json::from_str(&client.available_releases().await?)?;
			let body = client.feature_releases(&platform, available.most_recent_feature_release, 0, 1).await?;
			body.ok_or(JavaError::Status(StatusCode::NOT_FOUND))
		})
		.await
	}

	async fn _feature_releases() -> String {
		read_or_record("temurin_feature_releases_21_linux_x64.json", || async {
			let client = TemurinClient::new(http(), TemurinOptions::default());
			let platform = TemurinPlatform { os: "linux", arch: "x64" };
			let body = client.feature_releases(&platform, 21, 0, 20).await?;
			body.ok_or(JavaError::Status(StatusCode::NOT_FOUND))
		})
		.await
	}

	async fn _release_by_name() -> String {
		read_or_record("temurin_jdk-21.0.13.1+2_linux_x64.json", || async {
			let client = TemurinClient::new(http(), TemurinOptions::default());
			let platform = TemurinPlatform { os: "linux", arch: "x64" };
			let body = client.release_name(&platform, "jdk-21.0.13.1+2").await?;
			body.ok_or(JavaError::Status(StatusCode::NOT_FOUND))
		})
		.await
	}

	#[tokio::test]
	async fn resolves_latest_from_snapshot() {
		let available = _available_releases().await;
		let latest = _latest_releases().await;
		let major = serde_json::from_str::<TemurinAvailableReleases>(&available)
			.unwrap()
			.most_recent_feature_release;
		let server = MockServer::start().await;
		Mock::given(method("GET"))
			.and(path(TemurinClient::available_releases_path()))
			.respond_with(ResponseTemplate::new(200).set_body_string(available))
			.mount(&server)
			.await;
		// only the newest release of the most recent feature release is fetched
		Mock::given(method("GET"))
			.and(path(TemurinClient::feature_releases_path(major)))
			.and(query_param("os", "linux"))
			.and(query_param("architecture", "x64"))
			.and(query_param("page", "0"))
			.and(query_param("page_size", "1"))
			.respond_with(ResponseTemplate::new(200).set_body_string(latest.clone()))
			.mount(&server)
			.await;
		let res = _backend(&server).resolve(&_request("latest")).await.unwrap();
		let releases: Vec<TemurinRelease> = serde_json::from_str(&latest).unwrap();
		let package = &releases[0].binaries[0].package;
		assert_eq!(res.version(), "27.0.1.1+4");
		assert_eq!(res.url(), package.link);
		assert_eq!(res.size(), package.size);
		assert_eq!(res.format(), &ArchiveFormat::TarGz);
		assert_eq!(res.checksum(), package.checksum);
		// temurin publishes no 32-bit linux build
		let backend = JavaBackend::new(http(), TemurinOptions {
			api_url: server.uri(),
			target: _target("linux", "x86", "gnu"),
		});
		let error = backend.resolve(&_request("latest")).await.err().unwrap();
		assert!(matches!(error, JavaError::UnsupportedPlatform { .. }), "{error}");
	}

	#[tokio::test]
	async fn resolves_prefixes_from_snapshot() {
		let releases = _feature_releases().await;
		let server = MockServer::start().await;
		Mock::given(method("GET"))
			.and(path(TemurinClient::feature_releases_path(21)))
			.and(query_param("os", "linux"))
			.and(query_param("architecture", "x64"))
			.and(query_param("page", "0"))
			.and(query_param("page_size", "20"))
			.respond_with(ResponseTemplate::new(200).set_body_string(releases))
			.mount(&server)
			.await;
		let backend = _backend(&server);
		let expected = [
			("21", "21.0.13.1+2"),
			("21.0", "21.0.13.1+2"),
			("21.0.12", "21.0.12.1+1"), // a respin counts under its security release
			("21.0.1", "21.0.1+12"),    // whole components so 21.0.1 is not 21.0.13
			("21.0.0", "21+35"),
		];
		for (version, release) in expected {
			let res = backend.resolve(&_request(version)).await.unwrap();
			assert_eq!(res.version(), release, "{version}");
		}
		// a prefix missing from the releases or an unknown feature release finds nothing
		for version in ["21.0.99", "99"] {
			let error = backend.resolve(&_request(version)).await.err().unwrap();
			assert!(matches!(error, JavaError::NoMatchingVersion(_)), "{version}: {error}");
		}
	}

	#[tokio::test]
	async fn resolves_exact_from_snapshot() {
		let release = _release_by_name().await;
		let server = MockServer::start().await;
		Mock::given(method("GET"))
			.and(path(TemurinClient::release_name_path("jdk-21.0.13.1+2")))
			.and(query_param("os", "linux"))
			.and(query_param("architecture", "x64"))
			.respond_with(ResponseTemplate::new(200).set_body_string(release))
			.mount(&server)
			.await;
		let backend = _backend(&server);
		let res = backend.resolve(&_request("=21.0.13.1+2")).await.unwrap();
		let url = "https://github.com/adoptium/temurin21-binaries/releases/download/jdk-21.0.13.1%2B2/OpenJDK21U-jdk_x64_linux_hotspot_21.0.13.1_2.tar.gz";
		assert_eq!(res.version(), "21.0.13.1+2");
		assert_eq!(res.url(), url);
		assert_eq!(res.size(), 207869899);
		assert_eq!(res.format(), &ArchiveFormat::TarGz);
		assert_eq!(res.checksum(), "bb8a93f9ae6e7a693b2b721e85dbeff26ae1a77447985a8d7afcdd9c7cf6222e");
		// the api answers 404 for an unknown release name
		let error = backend.resolve(&_request("=21.0.99+1")).await.err().unwrap();
		assert!(matches!(error, JavaError::NoMatchingVersion(_)), "{error}");
	}

	#[tokio::test]
	async fn fetches_available_releases_once() {
		let available = _available_releases().await;
		let latest = _latest_releases().await;
		let server = MockServer::start().await;
		// the server fails the test on drop unless the release list was fetched exactly once
		Mock::given(method("GET"))
			.and(path(TemurinClient::available_releases_path()))
			.respond_with(ResponseTemplate::new(200).set_body_string(available))
			.expect(1)
			.mount(&server)
			.await;
		Mock::given(method("GET"))
			.and(query_param("page_size", "1"))
			.respond_with(ResponseTemplate::new(200).set_body_string(latest))
			.mount(&server)
			.await;
		let backend = _backend(&server);
		let request = _request("latest");
		// install resolves requests concurrently so both wait on one download
		let (first, second) = tokio::join!(backend.resolve(&request), backend.resolve(&request));
		first.unwrap();
		second.unwrap();
	}
}

#[cfg(test)]
mod temurin_unit_tests {
	use super::*;

	fn _target(os: &'static str, arch: &'static str, libc: &'static str) -> Target {
		Target { os, arch, libc }
	}

	#[test]
	fn names_releases_by_version() {
		// java 8 drops the dash before the version
		assert_eq!(_release_name("8u514-b01"), "jdk8u514-b01");
		assert_eq!(_release_name("21.0.13.1+2"), "jdk-21.0.13.1+2");
		assert_eq!(_release_name("25+36"), "jdk-25+36");
	}

	#[test]
	fn maps_targets_to_temurin_platforms() {
		let targets = [
			_target("linux", "x86_64", "gnu"),
			_target("linux", "x86_64", "musl"),
			_target("linux", "aarch64", "gnu"),
			_target("macos", "x86_64", ""),
			_target("macos", "aarch64", ""),
			_target("windows", "x86_64", "msvc"),
			_target("windows", "x86", "msvc"),
			_target("windows", "aarch64", "msvc"),
			_target("linux", "x86", "gnu"),
			_target("freebsd", "x86_64", ""),
		];
		let expected = [
			Some(("linux", "x64")),
			Some(("alpine-linux", "x64")),
			Some(("linux", "aarch64")),
			Some(("mac", "x64")),
			Some(("mac", "aarch64")),
			Some(("windows", "x64")),
			Some(("windows", "x32")),
			Some(("windows", "aarch64")),
			None, // temurin publishes 32-bit builds only for windows
			None,
		];
		for (target, expected) in targets.into_iter().zip(expected) {
			let platform = TemurinPlatform::from_target(&target).map(|platform| (platform.os, platform.arch));
			assert_eq!(platform, expected, "{target:?}");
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
