use std::path::{Path, PathBuf};
use std::{env, fmt};

use percent_encoding::utf8_percent_encode;
use regex::regex;
use reqwest::{Client, Response, StatusCode};
use semver::Version as Semver;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::_asset_selection::select_with;
use super::_backend::PATH_SEGMENT;
use crate::tools::lock::{self, GithubAsset, GithubLock, LockTarget};
use crate::tools::tool_request::GithubRequest;
use crate::tools::tool_spec::GithubIdentity;
use crate::tools::version::{Prefix, Version, split_lane, tag_version};

pub(crate) struct GithubBackend {
	client: GithubClient,
}

impl GithubBackend {
	pub(crate) fn new(http: Client, options: GithubOptions) -> Self {
		Self {
			client: GithubClient::new(http, options),
		}
	}

	pub(crate) async fn resolve(&self, req: &GithubRequest) -> Result<GithubLock, GithubError> {
		let release = self._select_release(&req.full_name, &req.lane, &req.version).await?;
		let assets = lock::select_assets(
			&LockTarget::ALL,
			|target| {
				let (index, _, format) = select_with(release.assets.iter().map(|asset| asset.name.as_str()), &target.target())?;
				let asset = &release.assets[index];
				// older github servers omit the digest and newer ones write 'sha256:<hex>'
				let integrity = asset.digest.as_deref().filter(|digest| digest.starts_with("sha256:")).unwrap_or_default();
				Some(GithubAsset {
					targets: vec![target],
					url: asset.browser_download_url.clone(),
					size: asset.size,
					format,
					integrity: integrity.to_owned(),
				})
			},
			|asset| (asset.url.as_str(), &mut asset.targets),
		);
		if assets.is_empty() {
			return Err(GithubError::NoAsset {
				full_name: req.full_name.clone(),
				tag: release.tag_name,
			});
		}
		Ok(GithubLock {
			identity: GithubIdentity {
				api_url: req.api_url.clone(),
				full_name: req.full_name.clone(),
				lane: req.lane.clone(),
				requested: req.version.clone(),
			},
			tag_name: release.tag_name,
			assets,
		})
	}

	async fn _select_release(&self, full_name: &str, lane: &str, version: &Version) -> Result<GithubRelease, GithubError> {
		match version {
			Version::Latest => {
				// repo-wide latest
				if lane.is_empty() {
					let raw = match self.client.latest_release(full_name).await {
						Ok(raw) => raw,
						Err(GithubError::Status(status)) if status == StatusCode::NOT_FOUND => {
							return Err(GithubError::NotFound {
								full_name: full_name.to_owned(),
								tag: "latest".to_owned(),
							});
						}
						Err(error) => return Err(error),
					};
					return Ok(serde_json::from_str(&raw)?);
				}
				// literal "{lane}latest" tag
				let literal = format!("{lane}latest");
				match self.client.release_by_tag(full_name, &literal).await {
					Ok(raw) => return Ok(serde_json::from_str(&raw)?),
					Err(GithubError::Status(status)) if status == StatusCode::NOT_FOUND => {}
					Err(error) => return Err(error),
				}
				// lane-scoped latest
				let mut page = 1;
				loop {
					let (body, has_next) = self.client.releases(full_name, page).await?;
					let releases: Vec<GithubRelease> = serde_json::from_str(&body)?;
					if let Some(release) = _pick_latest_release(releases, lane) {
						return Ok(release);
					}
					if !has_next || page == 3 {
						return Err(GithubError::NoMatchingVersion {
							full_name: full_name.to_owned(),
							version: format!("{lane}latest"),
						});
					}
					page += 1;
				}
			}
			Version::Prefix(prefix) => {
				let mut page = 1;
				loop {
					let (body, has_next) = self.client.releases(full_name, page).await?;
					let releases: Vec<GithubRelease> = serde_json::from_str(&body)?;
					if let Some(release) = _pick_release_from_prefix(releases, lane, prefix) {
						return Ok(release);
					}
					if !has_next || page == 3 {
						return Err(GithubError::NoMatchingVersion {
							full_name: full_name.to_owned(),
							version: format!("{lane}{prefix}"),
						});
					}
					page += 1;
				}
			}
			Version::Exact(value) => {
				let alternate = match value.strip_prefix('v') {
					Some(stripped) => stripped.to_owned(),
					None => format!("v{value}"),
				};
				let tags = if lane.is_empty() {
					[value.clone(), alternate]
				} else {
					[format!("{lane}{value}"), format!("{lane}{alternate}")]
				};
				for tag in tags {
					match self.client.release_by_tag(full_name, &tag).await {
						Ok(raw) => return Ok(serde_json::from_str(&raw)?),
						Err(GithubError::Status(status)) if status == StatusCode::NOT_FOUND => {}
						Err(error) => return Err(error),
					}
				}
				Err(GithubError::NotFound {
					full_name: full_name.to_owned(),
					tag: if lane.is_empty() { value.clone() } else { format!("{lane}{value}") },
				})
			}
		}
	}
}

fn _pick_latest_release(releases: Vec<GithubRelease>, lane: &str) -> Option<GithubRelease> {
	for release in releases {
		if release.draft || release.prerelease {
			continue;
		}
		let (tag_lane, version) = split_lane(&release.tag_name);
		if tag_lane != lane {
			continue;
		}
		let Some(parsed) = tag_version(version) else {
			continue;
		};
		if parsed.pre.is_empty() {
			return Some(release);
		}
	}
	None
}

fn _pick_release_from_prefix(releases: Vec<GithubRelease>, lane: &str, prefix: &Prefix) -> Option<GithubRelease> {
	let mut best: Option<(Semver, GithubRelease)> = None;
	for release in releases {
		if release.draft || release.prerelease {
			continue;
		}
		let (tag_lane, version) = split_lane(&release.tag_name);
		if tag_lane != lane {
			continue;
		}
		let Some(version) = prefix.matches_semver(version) else {
			continue;
		};
		if !version.pre.is_empty() {
			continue;
		}
		if best.as_ref().is_none_or(|(best, _)| version > *best) {
			best = Some((version, release));
		}
	}
	best.map(|(_, release)| release)
}

pub(crate) fn install_path(api_url: &str, full_name: &str, tag_name: &str) -> PathBuf {
	let suffix = if api_url.is_empty() {
		String::new()
	} else {
		let digest = Sha256::digest(api_url.as_bytes());
		let hash: String = digest.iter().take(4).map(|byte| format!("{byte:02x}")).collect();
		format!("_{hash}")
	};
	let full_name = full_name.to_ascii_lowercase();
	PathBuf::from(format!("github_{}{}/{}", full_name.replace(['.', '/', '-'], "_"), suffix, tag_component(tag_name)))
}

pub(crate) fn resolution_cache_path(data_dir: &Path, api_url: &str, full_name: &str) -> PathBuf {
	let install_path = install_path(api_url, full_name, "_");
	let prefix = install_path.parent().and_then(Path::file_name).expect("github install path has a prefix");
	data_dir.join("resolutions").join(prefix).with_extension("toml")
}

pub(crate) fn tag_component(tag_name: &str) -> String {
	let tag = tag_name.strip_prefix('v').filter(|rest| !rest.is_empty()).unwrap_or(tag_name).to_lowercase();
	let tag = regex!(r"[^a-z0-9_.+]").replace_all(&tag, "_").into_owned();
	// '.' and '..' would resolve outside the version directory
	if tag == "." || tag.is_empty() {
		"_".to_owned()
	} else if tag == ".." {
		"__".to_owned()
	} else {
		tag
	}
}

#[derive(Clone)]
pub(crate) struct GithubOptions {
	api_url: String,
	api_version: String,
	token: Option<String>,
}

impl GithubOptions {
	pub(crate) fn from_process() -> Self {
		let token = ["GITHUB_TOKEN", "GH_TOKEN"]
			.into_iter()
			.find_map(|key| env::var(key).ok())
			.map(|token| token.trim().to_owned())
			.filter(|token| !token.is_empty());
		Self { token, ..Self::default() }
	}

	pub(crate) fn with_api_url(mut self, api_url: &str) -> Self {
		if !api_url.is_empty() {
			self.api_url = api_url.to_owned();
		}
		self
	}
}

impl Default for GithubOptions {
	fn default() -> Self {
		Self {
			api_url: "https://api.github.com".to_owned(),
			api_version: "2026-03-10".to_owned(),
			token: None,
		}
	}
}

struct GithubClient {
	http: Client,
	options: GithubOptions,
}

impl GithubClient {
	fn latest_release_path(full_name: &str) -> String {
		format!("/repos/{full_name}/releases/latest")
	}

	fn releases_path(full_name: &str) -> String {
		format!("/repos/{full_name}/releases")
	}

	fn release_by_tag_path(full_name: &str, tag: &str) -> String {
		format!("/repos/{full_name}/releases/tags/{}", utf8_percent_encode(tag, PATH_SEGMENT))
	}

	fn new(http: Client, options: GithubOptions) -> Self {
		Self { http, options }
	}

	async fn latest_release(&self, full_name: &str) -> Result<String, GithubError> {
		let url = format!("{}{}", self.options.api_url, Self::latest_release_path(full_name));
		Ok(self._get(&url).await?.text().await?)
	}

	async fn releases(&self, full_name: &str, page: usize) -> Result<(String, bool), GithubError> {
		let url = format!("{}{}?per_page=100&page={page}", self.options.api_url, Self::releases_path(full_name));
		let response = self._get(&url).await?;
		let has_next = response
			.headers()
			.get(reqwest::header::LINK)
			.and_then(|value| value.to_str().ok())
			.is_some_and(|value| value.contains("rel=\"next\""));
		let body = response.text().await?;
		Ok((body, has_next))
	}

	async fn release_by_tag(&self, full_name: &str, tag: &str) -> Result<String, GithubError> {
		let url = format!("{}{}", self.options.api_url, Self::release_by_tag_path(full_name, tag));
		Ok(self._get(&url).await?.text().await?)
	}

	async fn _get(&self, url: &str) -> Result<Response, GithubError> {
		let mut request = self
			.http
			.get(url)
			.header("Accept", "application/vnd.github+json")
			.header("X-GitHub-Api-Version", self.options.api_version.as_str());
		if let Some(token) = &self.options.token {
			request = request.bearer_auth(token);
		}
		let response = request.send().await?;
		let status = response.status();
		if !status.is_success() {
			return Err(GithubError::Status(status));
		}
		Ok(response)
	}
}

#[derive(Deserialize)]
pub(crate) struct GithubRelease {
	pub(crate) tag_name: String,
	draft: bool,
	prerelease: bool,
	assets: Vec<GithubReleaseAsset>,
}

#[derive(Deserialize)]
struct GithubReleaseAsset {
	name: String,
	browser_download_url: String,
	size: u64,
	digest: Option<String>,
}

#[derive(Debug)]
pub(crate) enum GithubError {
	Http(reqwest::Error),
	Parse(serde_json::Error),
	Status(StatusCode),
	NotFound { full_name: String, tag: String },
	NoMatchingVersion { full_name: String, version: String },
	NoAsset { full_name: String, tag: String },
}

impl From<reqwest::Error> for GithubError {
	fn from(error: reqwest::Error) -> Self {
		Self::Http(error)
	}
}

impl From<serde_json::Error> for GithubError {
	fn from(error: serde_json::Error) -> Self {
		Self::Parse(error)
	}
}

impl fmt::Display for GithubError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Http(error) => write!(f, "github request failed: {error}"),
			Self::Parse(error) => write!(f, "github response parse failed: {error}"),
			Self::Status(status) => write!(f, "github returned {status}"),
			Self::NotFound { full_name, tag } => write!(f, "no release found for '{full_name}' at tag '{tag}'"),
			Self::NoMatchingVersion { full_name, version } => write!(f, "no release found for '{full_name}' matching version '{version}'"),
			Self::NoAsset { full_name, tag } => write!(f, "no compatible asset for '{full_name}' at tag '{tag}'"),
		}
	}
}

impl std::error::Error for GithubError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		match self {
			Self::Http(error) => Some(error),
			Self::Parse(error) => Some(error),
			Self::Status(_) => None,
			Self::NotFound { .. } => None,
			Self::NoMatchingVersion { .. } => None,
			Self::NoAsset { .. } => None,
		}
	}
}

#[cfg(test)]
mod tests {
	use wiremock::matchers::{method, path, query_param};
	use wiremock::{Mock, MockServer, ResponseTemplate};

	use super::*;
	use crate::backend::_backend::ArchiveFormat;
	use crate::backend::_fixtures::read_or_record;

	fn http() -> Client {
		Client::builder().user_agent(concat!("outpost/", env!("CARGO_PKG_VERSION"))).build().unwrap()
	}

	fn _backend(server: &MockServer) -> GithubBackend {
		GithubBackend::new(http(), GithubOptions {
			api_url: server.uri(),
			..GithubOptions::default()
		})
	}

	// the version carries the lane as in a spec, such as cli/1.0
	fn _request(full_name: &str, version: &str) -> GithubRequest {
		let (lane, version) = Version::parse_with_lane(version);
		GithubRequest {
			api_url: String::new(),
			full_name: full_name.to_owned(),
			lane: lane.to_owned(),
			version: version.unwrap(),
			search_paths: vec![PathBuf::new()],
			exposed: None,
			rename_shims: None,
		}
	}

	async fn _cli_latest() -> String {
		read_or_record("github_cli_cli_latest.json", || async {
			let client = GithubClient::new(http(), GithubOptions::from_process());
			client.latest_release("cli/cli").await
		})
		.await
	}

	async fn _magika_cli_latest() -> String {
		read_or_record("github_google_magika_cli_latest.json", || async {
			let client = GithubClient::new(http(), GithubOptions::from_process());
			client.release_by_tag("google/magika", "cli-latest").await
		})
		.await
	}

	async fn _magika_releases() -> String {
		read_or_record("github_google_magika_releases_1.json", || async {
			let client = GithubClient::new(http(), GithubOptions::from_process());
			let (body, _) = client.releases("google/magika", 1).await?;
			Ok::<_, GithubError>(body)
		})
		.await
	}

	async fn _cli_releases(page: usize) -> String {
		read_or_record(&format!("github_cli_cli_releases_{page}.json"), || async {
			let client = GithubClient::new(http(), GithubOptions::from_process());
			let (body, _) = client.releases("cli/cli", page).await?;
			Ok::<_, GithubError>(body)
		})
		.await
	}

	async fn _cli_exact() -> String {
		read_or_record("github_cli_cli_v2.102.1.json", || async {
			let client = GithubClient::new(http(), GithubOptions::from_process());
			client.release_by_tag("cli/cli", "v2.102.1").await
		})
		.await
	}

	async fn _magika_cli_exact() -> String {
		read_or_record("github_google_magika_v1.0.2.json", || async {
			let client = GithubClient::new(http(), GithubOptions::from_process());
			client.release_by_tag("google/magika", "cli/v1.0.2").await
		})
		.await
	}

	#[tokio::test]
	async fn resolves_latest_from_snapshot() {
		let body = _cli_latest().await;
		let server = MockServer::start().await;
		Mock::given(method("GET"))
			.and(path(GithubClient::latest_release_path("cli/cli")))
			.respond_with(ResponseTemplate::new(200).set_body_string(body.clone()))
			.mount(&server)
			.await;
		let backend = _backend(&server);
		let res = backend.resolve(&_request("cli/cli", "latest")).await.unwrap();
		let release: GithubRelease = serde_json::from_str(&body).unwrap();
		let locked = |name: &str, targets: &[LockTarget], format: ArchiveFormat| {
			let asset = release.assets.iter().find(|asset| asset.name == name).unwrap();
			GithubAsset {
				targets: targets.to_vec(),
				url: asset.browser_download_url.clone(),
				size: asset.size,
				format,
				integrity: asset.digest.clone().unwrap(),
			}
		};
		// every supported target gets an asset and the linux archives also serve musl
		#[rustfmt::skip]
		let expected = [
			locked("gh_2.103.3_linux_amd64.tar.gz", &[LockTarget::X86_64LinuxGnu, LockTarget::X86_64LinuxMusl], ArchiveFormat::TarGz),
			locked("gh_2.103.3_linux_arm64.tar.gz", &[LockTarget::Aarch64LinuxGnu, LockTarget::Aarch64LinuxMusl], ArchiveFormat::TarGz),
			locked("gh_2.103.3_macOS_amd64.zip", &[LockTarget::X86_64Macos], ArchiveFormat::Zip),
			locked("gh_2.103.3_macOS_arm64.zip", &[LockTarget::Aarch64Macos], ArchiveFormat::Zip),
			locked("gh_2.103.3_windows_amd64.zip", &[LockTarget::X86_64WindowsMsvc], ArchiveFormat::Zip),
			locked("gh_2.103.3_windows_arm64.zip", &[LockTarget::Aarch64WindowsMsvc], ArchiveFormat::Zip),
		];
		assert_eq!(res.tag_name, "v2.103.3");
		assert_eq!(res.assets, expected);
	}

	#[tokio::test]
	async fn resolves_literal_latest_from_snapshot() {
		let body = _magika_cli_latest().await;
		let server = MockServer::start().await;
		Mock::given(method("GET"))
			.and(path(GithubClient::release_by_tag_path("google/magika", "cli-latest")))
			.respond_with(ResponseTemplate::new(200).set_body_string(body))
			.mount(&server)
			.await;
		let backend = _backend(&server);
		let res = backend.resolve(&_request("google/magika", "cli-latest")).await.unwrap();
		assert_eq!(res.tag_name, "cli-latest");
	}

	#[tokio::test]
	async fn resolves_lane_latest_from_snapshot() {
		let body = _magika_releases().await;
		let server = MockServer::start().await;
		Mock::given(method("GET"))
			.and(path(GithubClient::release_by_tag_path("google/magika", "cli/latest")))
			.respond_with(ResponseTemplate::new(404))
			.expect(1)
			.mount(&server)
			.await;
		Mock::given(method("GET"))
			.and(path(GithubClient::releases_path("google/magika")))
			.and(query_param("per_page", "100"))
			.and(query_param("page", "1"))
			.respond_with(ResponseTemplate::new(200).set_body_string(body))
			.mount(&server)
			.await;
		let backend = _backend(&server);
		let res = backend.resolve(&_request("google/magika", "cli/latest")).await.unwrap();
		assert_eq!(res.tag_name, "cli/v1.1.0");
		server.verify().await;
	}

	#[tokio::test]
	async fn resolves_prefixes_from_snapshot() {
		let first = _cli_releases(1).await;
		let second = _cli_releases(2).await;
		let server = MockServer::start().await;
		let next = format!("{}{}?per_page=100&page=2", server.uri(), GithubClient::releases_path("cli/cli"));
		Mock::given(method("GET"))
			.and(path(GithubClient::releases_path("cli/cli")))
			.and(query_param("per_page", "100"))
			.and(query_param("page", "1"))
			.respond_with(
				ResponseTemplate::new(200)
					.insert_header("Link", format!("<{next}>; rel=\"next\""))
					.set_body_string(first),
			)
			.mount(&server)
			.await;
		Mock::given(method("GET"))
			.and(path(GithubClient::releases_path("cli/cli")))
			.and(query_param("per_page", "100"))
			.and(query_param("page", "2"))
			.respond_with(ResponseTemplate::new(200).set_body_string(second))
			.mount(&server)
			.await;
		let backend = _backend(&server);
		for (prefix, expected) in [
			("2", "v2.103.3"),
			("2.103", "v2.103.3"),
			("2.34", "v2.34.0"),
			("1", "v1.14.0"),
			("1.14", "v1.14.0"),
			("2.20", "v2.20.2"),
			("2.20.2", "v2.20.2"),
			("0.6", "v0.6.4"),
			("0", "v0.12.0"),
		] {
			let res = backend.resolve(&_request("cli/cli", prefix)).await.unwrap();
			assert_eq!(res.tag_name, expected, "{prefix}");
		}

		for prefix in ["3", "2.999"] {
			let error = backend.resolve(&_request("cli/cli", prefix)).await.err().unwrap();
			assert!(matches!(error, GithubError::NoMatchingVersion { .. }), "{prefix}: {error}");
		}
	}

	#[tokio::test]
	async fn resolves_lane_prefixes_from_snapshot() {
		let body = _magika_releases().await;
		let server = MockServer::start().await;
		Mock::given(method("GET"))
			.and(path(GithubClient::releases_path("google/magika")))
			.and(query_param("per_page", "100"))
			.and(query_param("page", "1"))
			.respond_with(ResponseTemplate::new(200).set_body_string(body))
			.mount(&server)
			.await;
		let backend = _backend(&server);
		for (version, expected) in [("cli/1", "cli/v1.1.0"), ("cli/1.0", "cli/v1.0.2"), ("cli/0.1", "cli/v0.1.4")] {
			let res = backend.resolve(&_request("google/magika", version)).await.unwrap();
			assert_eq!(res.tag_name, expected, "{version}");
		}
		// python releases match their lane but publish no archive
		for version in ["python-1", "python-0.6"] {
			let error = backend.resolve(&_request("google/magika", version)).await.err().unwrap();
			assert!(matches!(error, GithubError::NoAsset { .. }), "{version}: {error}");
		}

		for version in ["cli/9", "lib/1", "1"] {
			let error = backend.resolve(&_request("google/magika", version)).await.err().unwrap();
			assert!(matches!(error, GithubError::NoMatchingVersion { .. }), "{version}: {error}");
		}
	}

	#[tokio::test]
	async fn resolves_exact_from_snapshot() {
		let body = _cli_exact().await;
		let server = MockServer::start().await;
		Mock::given(method("GET"))
			.and(path(GithubClient::release_by_tag_path("cli/cli", "2.102.1")))
			.respond_with(ResponseTemplate::new(404))
			.mount(&server)
			.await;
		Mock::given(method("GET"))
			.and(path(GithubClient::release_by_tag_path("cli/cli", "v2.102.1")))
			.respond_with(ResponseTemplate::new(200).set_body_string(body.clone()))
			.mount(&server)
			.await;
		let backend = _backend(&server);
		let res = backend.resolve(&_request("cli/cli", "=2.102.1")).await.unwrap();
		let release: GithubRelease = serde_json::from_str(&body).unwrap();
		let asset = release.assets.iter().find(|asset| asset.name == "gh_2.102.1_linux_amd64.tar.gz").unwrap();
		let locked = res.assets.iter().find(|locked| locked.targets.contains(&LockTarget::X86_64LinuxGnu)).unwrap();
		assert_eq!(res.tag_name, "v2.102.1");
		assert_eq!(locked.url, asset.browser_download_url);
		assert_eq!(locked.size, asset.size);
		assert_eq!(locked.format, ArchiveFormat::TarGz);
		assert_eq!(Some(&locked.integrity), asset.digest.as_ref());
	}

	#[tokio::test]
	async fn resolves_lane_exact_from_snapshot() {
		let body = _magika_cli_exact().await;
		let server = MockServer::start().await;
		Mock::given(method("GET"))
			.and(path(GithubClient::release_by_tag_path("google/magika", "cli/1.0.2")))
			.respond_with(ResponseTemplate::new(404))
			.mount(&server)
			.await;
		Mock::given(method("GET"))
			.and(path(GithubClient::release_by_tag_path("google/magika", "cli/v1.0.2")))
			.respond_with(ResponseTemplate::new(200).set_body_string(body))
			.mount(&server)
			.await;
		let backend = _backend(&server);
		let res = backend.resolve(&_request("google/magika", "=cli/1.0.2")).await.unwrap();
		assert_eq!(res.tag_name, "cli/v1.0.2");
	}
}

#[cfg(test)]
mod unit_tests {
	use super::*;

	#[test]
	fn selects_newest_in_lane() {
		let releases = vec![
			GithubRelease {
				tag_name: "cli/1.9.1".to_owned(),
				draft: false,
				prerelease: false,
				assets: Vec::new(),
			},
			GithubRelease {
				tag_name: "cli/2.0.0".to_owned(),
				draft: false,
				prerelease: false,
				assets: Vec::new(),
			},
			GithubRelease {
				tag_name: "lib/9.0.0".to_owned(),
				draft: false,
				prerelease: false,
				assets: Vec::new(),
			},
		];
		let selected = _pick_latest_release(releases, "cli/").unwrap();
		assert_eq!(selected.tag_name, "cli/1.9.1");
	}

	#[test]
	fn skips_prerelease_in_lane() {
		let releases = vec![
			GithubRelease {
				tag_name: "cli/1.9.2".to_owned(),
				draft: false,
				prerelease: true,
				assets: Vec::new(),
			},
			GithubRelease {
				tag_name: "cli/1.9.1".to_owned(),
				draft: false,
				prerelease: false,
				assets: Vec::new(),
			},
		];
		let selected = _pick_latest_release(releases, "cli/").unwrap();
		assert_eq!(selected.tag_name, "cli/1.9.1");
	}

	#[test]
	fn selects_highest_stable_prefix_match() {
		let releases = vec![
			GithubRelease {
				tag_name: "v2.19.9".to_owned(),
				draft: false,
				prerelease: false,
				assets: Vec::new(),
			},
			GithubRelease {
				tag_name: "v2.20.0".to_owned(),
				draft: false,
				prerelease: false,
				assets: Vec::new(),
			},
			GithubRelease {
				tag_name: "v2.20.1".to_owned(),
				draft: false,
				prerelease: true,
				assets: Vec::new(),
			},
			GithubRelease {
				tag_name: "v2.20.2-rc.1".to_owned(),
				draft: false,
				prerelease: false,
				assets: Vec::new(),
			},
			GithubRelease {
				tag_name: "v3.0.0".to_owned(),
				draft: false,
				prerelease: false,
				assets: Vec::new(),
			},
		];
		let Version::Prefix(prefix) = Version::parse("2.20") else {
			panic!("not a prefix");
		};
		let selected = _pick_release_from_prefix(releases, "", &prefix).unwrap();
		assert_eq!(selected.tag_name, "v2.20.0");
	}

	#[test]
	fn selects_highest_across_components() {
		let releases = vec![
			GithubRelease {
				tag_name: "v2.9.9".to_owned(),
				draft: false,
				prerelease: false,
				assets: Vec::new(),
			},
			GithubRelease {
				tag_name: "v2.20.0".to_owned(),
				draft: false,
				prerelease: false,
				assets: Vec::new(),
			},
			GithubRelease {
				tag_name: "v2.20.1".to_owned(),
				draft: false,
				prerelease: false,
				assets: Vec::new(),
			},
		];
		let Version::Prefix(prefix) = Version::parse("2") else {
			panic!("not a prefix");
		};
		let selected = _pick_release_from_prefix(releases, "", &prefix).unwrap();
		assert_eq!(selected.tag_name, "v2.20.1");
	}

	#[test]
	fn selects_from_requested_lane() {
		let releases = vec![
			GithubRelease {
				tag_name: "cli/1.0.0".to_owned(),
				draft: false,
				prerelease: false,
				assets: Vec::new(),
			},
			GithubRelease {
				tag_name: "cli/1.1.0".to_owned(),
				draft: false,
				prerelease: false,
				assets: Vec::new(),
			},
			GithubRelease {
				tag_name: "lib/9.0.0".to_owned(),
				draft: false,
				prerelease: false,
				assets: Vec::new(),
			},
			GithubRelease {
				tag_name: "1.2.0".to_owned(),
				draft: false,
				prerelease: false,
				assets: Vec::new(),
			},
		];
		let Version::Prefix(prefix) = Version::parse("1") else {
			panic!("not a prefix");
		};
		let selected = _pick_release_from_prefix(releases, "cli/", &prefix).unwrap();
		assert_eq!(selected.tag_name, "cli/1.1.0");
	}

	#[test]
	fn selects_from_bare_tags() {
		let releases = vec![
			GithubRelease {
				tag_name: "cli/1.1.0".to_owned(),
				draft: false,
				prerelease: false,
				assets: Vec::new(),
			},
			GithubRelease {
				tag_name: "1.2.0".to_owned(),
				draft: false,
				prerelease: false,
				assets: Vec::new(),
			},
		];
		let Version::Prefix(prefix) = Version::parse("1") else {
			panic!("not a prefix");
		};
		let selected = _pick_release_from_prefix(releases, "", &prefix).unwrap();
		assert_eq!(selected.tag_name, "1.2.0");
	}

	#[test]
	fn selects_two_component_latest_tags() {
		let bare = vec![GithubRelease {
			tag_name: "2.21".to_owned(),
			draft: false,
			prerelease: false,
			assets: Vec::new(),
		}];
		assert_eq!(_pick_latest_release(bare, "").unwrap().tag_name, "2.21");

		let laned = vec![GithubRelease {
			tag_name: "cli/2.20".to_owned(),
			draft: false,
			prerelease: false,
			assets: Vec::new(),
		}];
		assert_eq!(_pick_latest_release(laned, "cli/").unwrap().tag_name, "cli/2.20");
	}

	#[test]
	fn selects_two_component_tags() {
		let bare = vec![
			GithubRelease {
				tag_name: "2.19.9".to_owned(),
				draft: false,
				prerelease: false,
				assets: Vec::new(),
			},
			GithubRelease {
				tag_name: "2.20".to_owned(),
				draft: false,
				prerelease: false,
				assets: Vec::new(),
			},
		];
		let Version::Prefix(prefix) = Version::parse("2") else {
			panic!("not a prefix");
		};
		assert_eq!(_pick_release_from_prefix(bare, "", &prefix).unwrap().tag_name, "2.20");

		let laned = vec![
			GithubRelease {
				tag_name: "cli/2.19.9".to_owned(),
				draft: false,
				prerelease: false,
				assets: Vec::new(),
			},
			GithubRelease {
				tag_name: "cli/2.20".to_owned(),
				draft: false,
				prerelease: false,
				assets: Vec::new(),
			},
		];
		assert_eq!(_pick_release_from_prefix(laned, "cli/", &prefix).unwrap().tag_name, "cli/2.20");
	}

	#[test]
	fn ignores_unrelated_prefix() {
		let releases = vec![GithubRelease {
			tag_name: "v2.20.1".to_owned(),
			draft: false,
			prerelease: false,
			assets: Vec::new(),
		}];
		let Version::Prefix(prefix) = Version::parse("3") else {
			panic!("not a prefix");
		};
		assert!(_pick_release_from_prefix(releases, "", &prefix).is_none());
	}
}

#[cfg(test)]
mod install_path_tests {
	use super::*;

	#[test]
	fn maps_lane_tags_to_safe_install_paths() {
		assert_eq!(install_path("", "google/magika", "cli/v1.0.0"), PathBuf::from("github_google_magika/cli_v1.0.0"));
	}

	#[test]
	fn maps_dot_tags_to_safe_install_paths() {
		for (tag, path) in [(".", "github_owner_repo/_"), ("..", "github_owner_repo/__"), ("", "github_owner_repo/_")] {
			assert_eq!(install_path("", "owner/repo", tag), PathBuf::from(path), "{tag}");
		}
	}

	#[test]
	fn lowercases_install_paths() {
		assert_eq!(install_path("", "Owner/Repo", "1.0.0"), PathBuf::from("github_owner_repo/1.0.0"));
	}
}
