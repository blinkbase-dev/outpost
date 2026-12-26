use std::path::PathBuf;
use std::{env, fmt};

use futures_util::future::try_join_all;
use reqwest::header::CONTENT_LENGTH;
use reqwest::{Client, StatusCode, Url};
use semver::Version as Semver;
use serde::Deserialize;
use tokio::sync::OnceCell;

use super::_asset_selection::select_with;
use super::_backend::version_slug;
use crate::tools::lock::{self, LockTarget, NodeAsset, NodeLock};
use crate::tools::tool_spec::NodeIdentity;
use crate::tools::version::{Version, tag_version};

pub(crate) struct NodeBackend {
	client: NodeClient,
	index: OnceCell<String>, // requests in one install share a single index download
}

impl NodeBackend {
	pub(crate) fn new(http: Client, options: NodeOptions) -> Self {
		Self {
			client: NodeClient::new(http, options),
			index: OnceCell::new(),
		}
	}

	pub(crate) async fn resolve(&self, identity: &NodeIdentity) -> Result<NodeLock, NodeError> {
		let releases: Vec<NodeRelease> = serde_json::from_str(self._index().await?)?;
		let release = _pick_release(releases, &identity.requested).ok_or_else(|| NodeError::NoMatchingVersion(identity.requested.to_string()))?;
		let shasums = self.client.shasums(&release.version).await?;
		// each line holds a sha256 then a file name
		let entries: Vec<(&str, &str)> = shasums
			.lines()
			.filter(|line| !line.contains('/')) // standalone binaries such as win-x64/node.exe do not include npm
			.filter_map(|line| {
				let mut parts = line.split_whitespace();
				Some((parts.next()?, parts.next()?))
			})
			.collect();
		let mut assets = lock::select_assets(
			&LockTarget::ALL,
			|target| {
				let platform = target.target();
				let (index, name, format) = select_with(entries.iter().map(|(_, name)| *name), &platform)?;
				// node marks musl builds in the name, so an unmarked linux build links glibc
				if platform.libc == "musl" && !name.contains("musl") {
					return None;
				}
				Some(NodeAsset {
					targets: vec![target],
					url: self.client.archive_url(&release.version, name).to_string(),
					size: 0,
					format,
					integrity: format!("sha256:{}", entries[index].0),
				})
			},
			|asset| (asset.url.as_str(), &mut asset.targets),
		);
		if assets.is_empty() {
			return Err(NodeError::NoAsset(release.version));
		}
		// the shasums list no sizes so every archive is asked for its own at once
		let sizes = try_join_all(assets.iter().map(|asset| self.client.size(&asset.url))).await?;
		for (asset, size) in assets.iter_mut().zip(sizes) {
			asset.size = size;
		}
		Ok(NodeLock {
			identity: identity.clone(),
			version: release.version,
			assets,
		})
	}

	async fn _index(&self) -> Result<&str, NodeError> {
		self.index.get_or_try_init(|| self.client.index()).await.map(String::as_str)
	}
}

fn _pick_release(releases: Vec<NodeRelease>, version: &Version) -> Option<NodeRelease> {
	let mut releases = releases.into_iter();
	match version {
		Version::Latest => _pick_highest(releases, |release| tag_version(&release.version)),
		Version::Prefix(prefix) => _pick_highest(releases, |release| prefix.matches_semver(&release.version)),
		Version::Exact(exact) => {
			let exact = exact.strip_prefix('v').unwrap_or(exact);
			releases.find(|release| release.version.strip_prefix('v').unwrap_or(&release.version) == exact)
		}
		Version::Native(_) => unreachable!("this backend never parses native versions"),
	}
}

// prereleases install only by exact version
fn _pick_highest(releases: impl Iterator<Item = NodeRelease>, parse: impl Fn(&NodeRelease) -> Option<Semver>) -> Option<NodeRelease> {
	let mut best: Option<(Semver, NodeRelease)> = None;
	for release in releases {
		let Some(version) = parse(&release) else {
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

pub(crate) fn install_path(lock: &NodeLock) -> PathBuf {
	PathBuf::from("core_node").join(version_slug(&lock.version))
}

#[derive(Clone)]
pub(crate) struct NodeOptions {
	dist_url: Url,
}

impl NodeOptions {
	pub(crate) fn from_process() -> Result<Self, NodeError> {
		let key = "OUTPOST_NODE_DIST_URL";
		let Some(url) = env::var(key).ok().filter(|url| !url.trim().is_empty()) else {
			return Ok(Self::default());
		};
		let dist_url = Url::parse(&url)
			.ok()
			.filter(|url| !url.cannot_be_a_base())
			.ok_or(NodeError::InvalidUrl { key, url })?;
		Ok(Self { dist_url })
	}

	pub(crate) fn asset_url_prefix(&self, version: &str) -> Url {
		let mut url = self.dist_url.clone();
		let name = format!("node-{version}-");
		url.path_segments_mut().expect("dist_url allows a path").pop_if_empty().extend([version, &name]);
		url
	}
}

impl Default for NodeOptions {
	fn default() -> Self {
		Self {
			dist_url: Url::parse("https://nodejs.org/dist").expect("default url is valid"),
		}
	}
}

struct NodeClient {
	http: Client,
	options: NodeOptions,
}

impl NodeClient {
	fn new(http: Client, options: NodeOptions) -> Self {
		Self { http, options }
	}

	fn index_url(&self) -> Url {
		let mut url = self.options.dist_url.clone();
		url.path_segments_mut().expect("dist_url allows a path").pop_if_empty().push("index.json");
		url
	}

	fn archive_url(&self, version: &str, name: &str) -> Url {
		let mut url = self.options.dist_url.clone();
		url.path_segments_mut().expect("dist_url allows a path").pop_if_empty().extend([version, name]);
		url
	}

	async fn index(&self) -> Result<String, NodeError> {
		self._get(self.index_url()).await
	}

	async fn shasums(&self, version: &str) -> Result<String, NodeError> {
		self._get(self.archive_url(version, "SHASUMS256.txt")).await
	}

	async fn _get(&self, url: Url) -> Result<String, NodeError> {
		let response = self.http.get(url).send().await?;
		let status = response.status();
		if !status.is_success() {
			return Err(NodeError::Status(status));
		}
		Ok(response.text().await?)
	}

	// reqwest reports a zero length for head responses so the header is read directly
	async fn size(&self, url: &str) -> Result<u64, NodeError> {
		let response = self.http.head(url).send().await?;
		let status = response.status();
		if !status.is_success() {
			return Err(NodeError::Status(status));
		}
		response
			.headers()
			.get(CONTENT_LENGTH)
			.and_then(|value| value.to_str().ok())
			.and_then(|value| value.parse().ok())
			.ok_or_else(|| NodeError::MissingSize(url.to_owned()))
	}
}

#[cfg(test)]
mod client_fixtures {
	use wiremock::matchers::{method, path};
	use wiremock::{Mock, ResponseTemplate};

	use super::*;
	use crate::backend::_fixtures::{http, read_or_record};

	impl NodeClient {
		pub(super) fn client() -> Self {
			Self::new(http(), NodeOptions::default())
		}

		pub(super) async fn snapshot_index(&self) -> String {
			let name = "node_index.json";
			read_or_record(name, || self.index()).await
		}

		pub(super) fn mock_index(&self, response: ResponseTemplate) -> Mock {
			Mock::given(method("GET")).and(path(self.index_url().path())).respond_with(response)
		}

		pub(super) async fn snapshot_shasums(&self, version: &str) -> String {
			let name = format!("node_{version}_shasums256.txt");
			read_or_record(&name, || self.shasums(version)).await
		}

		pub(super) fn mock_shasums(&self, version: &str, response: ResponseTemplate) -> Mock {
			Mock::given(method("GET"))
				.and(path(self.archive_url(version, "SHASUMS256.txt").path()))
				.respond_with(response)
		}

		pub(super) fn mock_size(&self, version: &str, name: &str, response: ResponseTemplate) -> Mock {
			Mock::given(method("HEAD"))
				.and(path(self.archive_url(version, name).path()))
				.respond_with(response)
		}
	}
}

// one entry of index.json
#[derive(Deserialize)]
pub(crate) struct NodeRelease {
	pub(crate) version: String,
}

#[derive(Debug)]
pub(crate) enum NodeError {
	Http(reqwest::Error),
	Parse(serde_json::Error),
	Status(StatusCode),
	InvalidUrl { key: &'static str, url: String },
	NoMatchingVersion(String),
	NoAsset(String),
	MissingSize(String),
}

impl From<reqwest::Error> for NodeError {
	fn from(error: reqwest::Error) -> Self {
		Self::Http(error)
	}
}

impl From<serde_json::Error> for NodeError {
	fn from(error: serde_json::Error) -> Self {
		Self::Parse(error)
	}
}

impl fmt::Display for NodeError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Http(error) => write!(f, "node request failed:\n{error}"),
			Self::Parse(error) => write!(f, "node index parse failed:\n{error}"),
			Self::Status(status) => write!(f, "node dist returned {status}"),
			Self::InvalidUrl { key, url } => write!(f, "invalid url '{url}' in {key}"),
			Self::NoMatchingVersion(version) => write!(f, "no node release found matching version '{version}'"),
			Self::NoAsset(version) => write!(f, "no node {version} build for a supported platform"),
			Self::MissingSize(url) => write!(f, "node dist returned no size for '{url}'"),
		}
	}
}

impl std::error::Error for NodeError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		match self {
			Self::Http(error) => Some(error),
			Self::Parse(error) => Some(error),
			Self::Status(_) => None,
			Self::InvalidUrl { .. } => None,
			Self::NoMatchingVersion(_) => None,
			Self::NoAsset(_) => None,
			Self::MissingSize(_) => None,
		}
	}
}

#[cfg(test)]
mod tests {
	use wiremock::matchers::method;
	use wiremock::{Mock, MockServer, ResponseTemplate};

	use super::*;
	use crate::backend::_backend::ArchiveFormat;
	use crate::backend::_fixtures::http;

	fn _backend(server: &MockServer) -> NodeBackend {
		NodeBackend::new(http(), NodeOptions {
			dist_url: format!("{}/dist", server.uri()).parse().unwrap(),
		})
	}

	#[tokio::test]
	async fn resolves_archive_from_snapshot() {
		let server = MockServer::start().await;
		let node = NodeClient::client();
		let index = node.snapshot_index().await;
		let response = ResponseTemplate::new(200).set_body_string(index);
		node.mock_index(response).mount(&server).await;
		let shasums = node.snapshot_shasums("v26.13.1").await;
		let response = ResponseTemplate::new(200).set_body_string(&shasums);
		node.mock_shasums("v26.13.1", response).mount(&server).await;
		let identity = NodeIdentity {
			requested: Version::parse("26.13.1"),
		};
		let mut expected = Vec::new();
		// node publishes no arm64 musl archive so that target gets nothing
		let archives = [
			("node-v26.13.1-linux-x64.tar.gz", LockTarget::X86_64LinuxGnu, ArchiveFormat::TarGz),
			("node-v26.13.1-linux-arm64.tar.gz", LockTarget::Aarch64LinuxGnu, ArchiveFormat::TarGz),
			("node-v26.13.1-linux-x64-musl.tar.gz", LockTarget::X86_64LinuxMusl, ArchiveFormat::TarGz),
			("node-v26.13.1-darwin-x64.tar.gz", LockTarget::X86_64Macos, ArchiveFormat::TarGz),
			("node-v26.13.1-darwin-arm64.tar.gz", LockTarget::Aarch64Macos, ArchiveFormat::TarGz),
			("node-v26.13.1-win-x64.zip", LockTarget::X86_64WindowsMsvc, ArchiveFormat::Zip),
			("node-v26.13.1-win-arm64.zip", LockTarget::Aarch64WindowsMsvc, ArchiveFormat::Zip),
		];
		for (name, target, format) in archives {
			// the size request must reach the selected archive
			let response = ResponseTemplate::new(200).insert_header("content-length", "1234");
			node.mock_size("v26.13.1", name, response).mount(&server).await;
			// the checksum comes from the line that names the selected archive
			let checksum = shasums.lines().find_map(|line| {
				let mut parts = line.split_whitespace();
				let checksum = parts.next()?;
				(parts.next()? == name).then_some(checksum)
			});
			expected.push(NodeAsset {
				targets: vec![target],
				url: format!("{}/dist/v26.13.1/{name}", server.uri()),
				size: 1234,
				format,
				integrity: format!("sha256:{}", checksum.unwrap()),
			});
		}
		let backend = _backend(&server);
		let res = backend.resolve(&identity).await.unwrap();
		assert_eq!(res.version, "v26.13.1");
		assert_eq!(res.assets, expected);
	}

	#[tokio::test]
	async fn fetches_index_once() {
		let server = MockServer::start().await;
		let node = NodeClient::client();
		// the server fails the test on drop unless the index was fetched exactly once
		let index = node.snapshot_index().await;
		let response = ResponseTemplate::new(200).set_body_string(index);
		node.mock_index(response).expect(1).mount(&server).await;
		// shasums are fetched per version so they are not counted
		let shasums = node.snapshot_shasums("v26.13.1").await;
		let response = ResponseTemplate::new(200).set_body_string(shasums);
		node.mock_shasums("v26.13.1", response).mount(&server).await;
		Mock::given(method("HEAD"))
			.respond_with(ResponseTemplate::new(200).insert_header("content-length", "1234"))
			.mount(&server)
			.await;
		let backend = _backend(&server);
		let (exact, prefix) = (
			NodeIdentity {
				requested: Version::parse("26.13.1"),
			},
			NodeIdentity {
				requested: Version::parse("26"),
			},
		);
		// install resolves requests concurrently so both wait on one download
		let (first, second) = tokio::join!(backend.resolve(&exact), backend.resolve(&prefix));
		first.unwrap();
		second.unwrap();
	}

	#[tokio::test]
	async fn picks_release_from_snapshot() {
		let index = NodeClient::client().snapshot_index().await;
		let pick = |version: &str| {
			let releases: Vec<NodeRelease> = serde_json::from_str(&index).unwrap();
			_pick_release(releases, &Version::parse(version)).map(|release| release.version)
		};
		// latest and prefixes skip the v27 prereleases and pick the highest stable
		assert_eq!(pick("latest").as_deref(), Some("v26.13.1"));
		assert_eq!(pick("26").as_deref(), Some("v26.13.1"));
		assert_eq!(pick("26.12").as_deref(), Some("v26.12.1"));
		// a full version is a prefix unless marked exact
		assert_eq!(pick("26.12.0").as_deref(), Some("v26.12.0"));
		// an exact version matches with or without the v
		assert_eq!(pick("v26.12.0").as_deref(), Some("v26.12.0"));
		assert_eq!(pick("=26.12.0").as_deref(), Some("v26.12.0"));
		// a prerelease installs only by exact version
		assert_eq!(pick("v27.0.0-alpha.0.1.0").as_deref(), Some("v27.0.0-alpha.0.1.0"));
		// a version missing from the index picks nothing
		assert_eq!(pick("99"), None);
	}
}
