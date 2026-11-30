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
