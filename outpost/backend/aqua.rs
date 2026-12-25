use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::{fmt, io};

use outpost_aqua_registry::{
	AquaArch,
	AquaAsset as RegistryAsset,
	AquaAssetFile,
	AquaChecksumAlgorithm,
	AquaFormat,
	AquaOs,
	AquaPackageError,
	AquaPackageType,
	AquaPackageView,
	AquaPlatform,
	AquaRegistry,
	AquaRegistryError,
	AquaVersionProvider,
};
use reqwest::{Client, StatusCode, Url};
use same_file::is_same_file;
use semver::Version as Semver;
use sha2::{Digest, Sha256};
use tokio::sync::OnceCell;
use tokio::task::JoinError;

use super::_backend::ArchiveFormat;
use super::github::{GithubClient, GithubError, GithubOptions, GithubRelease, GithubTag, tag_component};
use crate::tools::_lib::{is_executable, make_executable};
use crate::tools::lock::{AquaAsset, AquaLock, LockTarget};
use crate::tools::tool_spec::AquaIdentity;
use crate::tools::version::{Version, split_lane, tag_version};

const REGISTRY_REPO: &str = "aquaproj/aqua-registry";

pub(crate) struct AquaBackend {
	client: AquaClient,
	registry: OnceCell<AquaRegistry>, // tools in one install share a single parsed registry
}

impl AquaBackend {
	pub(crate) fn new(http: Client, options: AquaOptions, data_dir: &Path) -> Self {
		Self {
			client: AquaClient::new(http, options, data_dir),
			registry: OnceCell::new(),
		}
	}

	pub(crate) async fn resolve(&self, identity: &AquaIdentity) -> Result<AquaLock, AquaError> {
		let registry = self._registry().await?;
		let package = registry.package(&identity.name).ok_or_else(|| AquaError::NoPackage(identity.name.clone()))?;
		let view = AquaPackageView::new(package);
		let version = self._select_version(identity, &view).await?;
		let github_release = OnceCell::new();
		let mut checksum_files = HashMap::new();
		let mut assets: Vec<AquaAsset> = Vec::new();
		for (target, asset) in _select_assets(identity, view, &version)? {
			let format = _format(asset.format);
			let files = _files(&identity.name, &format, &asset.files)?;
			// one download can hold different files per target, such as bin/tool and bin/tool.exe
			if let Some(locked) = assets.iter_mut().find(|locked| locked.url == asset.url.as_str() && locked.files == files) {
				locked.targets.push(target);
				continue;
			}
			// get the size and digest from the release
			let (size, digest) = match asset.r#type {
				AquaPackageType::GithubRelease => {
					let release = github_release
						.get_or_try_init(|| _find_github_release(&self.client.github, &asset, &version))
						.await?;
					let mut release_assets = release.iter().flat_map(|release: &GithubRelease| &release.assets);
					let release_asset = release_assets.find(|release_asset| release_asset.name == asset.name);
					let size = release_asset.map(|release_asset| release_asset.size);
					let digest = release_asset.and_then(|release_asset| release_asset.digest.clone());
					(size, digest.filter(|digest| digest.starts_with("sha256:")))
				}
				_ => (None, None),
			};
			let integrity = match digest {
				Some(digest) => digest,
				None => _find_checksum(&self.client, &asset, &mut checksum_files).await?,
			};
			assets.push(AquaAsset {
				targets: vec![target],
				url: asset.url.into(),
				size,
				format,
				integrity,
				files,
			});
		}
		Ok(AquaLock {
			identity: identity.clone(),
			version,
			assets,
		})
	}

	async fn _registry(&self) -> Result<&AquaRegistry, AquaError> {
		let parse = || async {
			let registry = self.client.registry().await?;
			let task = tokio::task::spawn_blocking(move || AquaRegistry::parse(&registry)); // slow enough to hold up other tools
			Ok(task.await??)
		};
		self.registry.get_or_try_init(parse).await
	}

	async fn _select_version(&self, identity: &AquaIdentity, view: &AquaPackageView<'_>) -> Result<String, AquaError> {
		let github = &self.client.github;
		let version = match &identity.requested {
			Version::Latest => match view.version_provider()? {
				Some(AquaVersionProvider::GithubReleases { owner, repo }) => _latest_github_release(github, &format!("{owner}/{repo}"), view).await?,
				Some(AquaVersionProvider::GithubTags { owner, repo }) => _latest_github_tag(github, &format!("{owner}/{repo}"), view).await?,
				Some(AquaVersionProvider::ForgeReleases { .. }) | None => return Err(AquaError::UnsupportedLatest(identity.name.clone())),
			},
			Version::Prefix(_) => {
				return Err(AquaError::UnsupportedPrefix {
					name: identity.name.clone(),
					version: identity.requested.to_string(),
				});
			}
			Version::Exact(version) => _exact_version(github, view, version).await?,
			Version::Native(_) => unreachable!("this backend never parses native versions"),
		};
		version.ok_or_else(|| AquaError::NoMatchingVersion {
			name: identity.name.clone(),
			version: identity.requested.to_string(),
		})
	}
}

async fn _latest_github_release(github: &GithubClient, full_name: &str, view: &AquaPackageView<'_>) -> Result<Option<String>, AquaError> {
	match github.latest_release(full_name).await {
		Ok(raw) => {
			let release: GithubRelease = serde_json::from_str(&raw).map_err(GithubError::from)?;
			if view.accepts_version(&release.tag_name)? {
				return Ok(Some(release.tag_name));
			}
		}
		Err(GithubError::Status(StatusCode::NOT_FOUND)) => {}
		Err(error) => return Err(error.into()),
	}
	// a repository can release several tools, so find the newest release of this one
	for page in 1..=3 {
		let (body, has_next) = github.releases(full_name, page).await?;
		let releases: Vec<GithubRelease> = serde_json::from_str(&body).map_err(GithubError::from)?;
		for release in releases {
			if !release.draft && !release.prerelease && view.accepts_version(&release.tag_name)? {
				return Ok(Some(release.tag_name));
			}
		}
		if !has_next {
			break;
		}
	}
	Ok(None)
}

// tags are sorted by name from high to low, so pick the highest version, or the first tag if none look like versions
async fn _latest_github_tag(github: &GithubClient, full_name: &str, view: &AquaPackageView<'_>) -> Result<Option<String>, AquaError> {
	let mut best: Option<(Option<Semver>, String)> = None;
	for page in 1..=3 {
		let (body, has_next) = github.tags(full_name, page).await?;
		let tags: Vec<GithubTag> = serde_json::from_str(&body).map_err(GithubError::from)?;
		for tag in tags {
			let version = tag_version(&tag.name).or_else(|| tag_version(split_lane(&tag.name).1));
			if version.as_ref().is_some_and(|version| !version.pre.is_empty()) || !view.accepts_version(&tag.name)? {
				continue;
			}
			if best.as_ref().is_none_or(|(best, _)| version > *best) {
				best = Some((version, tag.name));
			}
		}
		if !has_next {
			break;
		}
	}
	Ok(best.map(|(_, tag)| tag))
}

async fn _exact_version(github: &GithubClient, view: &AquaPackageView<'_>, version: &str) -> Result<Option<String>, AquaError> {
	let alternate = match version.strip_prefix('v') {
		Some(stripped) => stripped.to_owned(),
		None => format!("v{version}"),
	};
	for tag in [version.to_owned(), alternate] {
		match view.clone().with_version(&tag).version_provider()? {
			// some tags have no release so only the tag is checked
			Some(AquaVersionProvider::GithubReleases { owner, repo } | AquaVersionProvider::GithubTags { owner, repo }) => {
				match github.tag(&format!("{owner}/{repo}"), &tag).await {
					Ok(_) => return Ok(Some(tag)),
					Err(GithubError::Status(StatusCode::NOT_FOUND)) => {}
					Err(error) => return Err(error.into()),
				}
			}
			// nowhere to check so the version is used as written
			Some(AquaVersionProvider::ForgeReleases { .. }) | None => return Ok(Some(tag)),
		}
	}
	Ok(None)
}

fn _select_assets(identity: &AquaIdentity, view: AquaPackageView<'_>, version: &str) -> Result<Vec<(LockTarget, RegistryAsset)>, AquaError> {
	let view = view.with_version(version);
	let mut assets = Vec::new();
	for target in LockTarget::ALL {
		match view.clone().with_platform(&_platform(target)).asset(&identity.vars) {
			Ok(Some(asset)) if asset.private => return Err(AquaError::UnsupportedPrivate(identity.name.clone())),
			Ok(Some(asset)) => assets.push((target, asset)),
			// some packages have a pkg or dmg for macos but archives for the other targets
			Ok(None) | Err(AquaPackageError::UnsupportedType(_) | AquaPackageError::UnknownFormat(_) | AquaPackageError::UnsupportedFormat(_)) => {}
			Err(error) => return Err(error.into()),
		}
	}
	if assets.is_empty() {
		return Err(AquaError::NoAsset {
			name: identity.name.clone(),
			version: version.to_owned(),
		});
	}
	Ok(assets)
}

fn _platform(target: LockTarget) -> AquaPlatform<'static> {
	let (os, arch, variants): (_, _, &[_]) = match target {
		LockTarget::X86_64LinuxGnu => (AquaOs::Linux, AquaArch::Amd64, &[("libc", "glibc")]),
		LockTarget::Aarch64LinuxGnu => (AquaOs::Linux, AquaArch::Arm64, &[("libc", "glibc")]),
		LockTarget::X86_64LinuxMusl => (AquaOs::Linux, AquaArch::Amd64, &[("libc", "musl")]),
		LockTarget::Aarch64LinuxMusl => (AquaOs::Linux, AquaArch::Arm64, &[("libc", "musl")]),
		LockTarget::X86_64Macos => (AquaOs::Darwin, AquaArch::Amd64, &[]),
		LockTarget::Aarch64Macos => (AquaOs::Darwin, AquaArch::Arm64, &[]),
		LockTarget::X86_64WindowsMsvc => (AquaOs::Windows, AquaArch::Amd64, &[]),
		LockTarget::Aarch64WindowsMsvc => (AquaOs::Windows, AquaArch::Arm64, &[]),
	};
	AquaPlatform { os, arch, variants }
}

fn _format(format: AquaFormat) -> ArchiveFormat {
	match format {
		AquaFormat::Raw => ArchiveFormat::Raw,
		AquaFormat::Gz => ArchiveFormat::Gz,
		AquaFormat::Xz => ArchiveFormat::Xz,
		AquaFormat::Zst => ArchiveFormat::Zst,
		AquaFormat::Tar => ArchiveFormat::Tar,
		AquaFormat::TarGz => ArchiveFormat::TarGz,
		AquaFormat::TarXz => ArchiveFormat::TarXz,
		AquaFormat::TarZst => ArchiveFormat::TarZst,
		AquaFormat::Zip => ArchiveFormat::Zip,
	}
}

fn _files(name: &str, format: &ArchiveFormat, asset_files: &[AquaAssetFile]) -> Result<BTreeMap<String, String>, AquaError> {
	let mut files = BTreeMap::new();
	for file in asset_files {
		// a package can choose the name of a link, but install only creates links named after the command
		if file.link.as_ref().is_some_and(|link| Path::new(link) != link_path(&file.name, &file.path)) {
			return Err(AquaError::UnsupportedLink {
				name: name.to_owned(),
				command: file.name.clone(),
			});
		}
		files.insert(file.name.clone(), file.path.clone());
	}
	// the download is one file, so every command must point to it
	if format.is_single_file() {
		let first = files.values().next();
		if files.values().any(|path| path.contains('/') || Some(path) != first) {
			return Err(AquaError::UnsupportedFiles(name.to_owned()));
		}
	}
	Ok(files)
}

async fn _find_github_release(github: &GithubClient, asset: &RegistryAsset, version: &str) -> Result<Option<GithubRelease>, AquaError> {
	let (Some(owner), Some(repo)) = (&asset.repo_owner, &asset.repo_name) else {
		return Ok(None);
	};
	match github.release_by_tag(&format!("{owner}/{repo}"), version).await {
		Ok(raw) => Ok(Some(serde_json::from_str(&raw).map_err(GithubError::from)?)),
		Err(GithubError::Status(StatusCode::NOT_FOUND)) => Ok(None),
		Err(error) => Err(error.into()),
	}
}

// read the checksum from the checksum file of the package, or return an empty one
async fn _find_checksum(
	client: &AquaClient,
	asset: &RegistryAsset,
	checksum_files: &mut HashMap<Url, String>, // downloaded checksum files by url, reused across targets
) -> Result<String, AquaError> {
	let Some(checksum) = &asset.checksum else {
		return Ok(String::new());
	};
	let algorithm = match checksum.algorithm {
		AquaChecksumAlgorithm::Sha256 => "sha256",
		AquaChecksumAlgorithm::Sha512 => "sha512",
		AquaChecksumAlgorithm::Md5 | AquaChecksumAlgorithm::Sha1 | AquaChecksumAlgorithm::Unknown => return Ok(String::new()),
	};
	let content = match checksum_files.entry(checksum.url.clone()) {
		Entry::Occupied(entry) => entry.into_mut(),
		Entry::Vacant(entry) => entry.insert(client.text(checksum.url.clone()).await?),
	};
	let digest = checksum.find(content, &asset.name).map_err(AquaPackageError::from)?;
	Ok(format!("{algorithm}:{digest}"))
}

// vars can change the download at the same version so the folder name includes their hash
pub(crate) fn install_path(lock: &AquaLock) -> PathBuf {
	let name = lock.identity.name.to_ascii_lowercase().replace(['.', '/', '-'], "_");
	let mut version = tag_component(&lock.version);
	if !lock.identity.vars.is_empty() {
		let content = serde_json::to_vec(&lock.identity.vars).expect("vars have string keys");
		let digest = Sha256::digest(content);
		let hash: String = digest.iter().take(4).map(|byte| format!("{byte:02x}")).collect();
		version = format!("{version}_{hash}");
	}
	PathBuf::from(format!("aqua_{name}")).join(version)
}

// maps each command name to its link path inside the install folder
pub(crate) fn tool_binaries(lock: &AquaLock, target: LockTarget) -> BTreeMap<PathBuf, PathBuf> {
	let asset = lock.assets.iter().find(|asset| asset.targets.contains(&target));
	let files = asset.into_iter().flat_map(|asset| &asset.files);
	files.map(|(command, file)| (PathBuf::from(command), link_path(command, file))).collect()
}

pub(crate) fn has_links(lock: &AquaLock, install_dir: &Path, target: LockTarget) -> bool {
	let asset = lock.assets.iter().find(|asset| asset.targets.contains(&target));
	asset.into_iter().flat_map(|asset| &asset.files).all(|(command, file)| {
		let path = install_dir.join(file);
		let link = install_dir.join(link_path(command, file));
		let is_usable = std::fs::metadata(&link).is_ok_and(|metadata| metadata.is_file() && is_executable(&metadata));
		is_usable && is_same_file(path, link).unwrap_or_default()
	})
}

pub(crate) fn create_links(lock: &AquaLock, install_dir: &Path, target: LockTarget) -> Result<(), AquaError> {
	let asset = lock.assets.iter().find(|asset| asset.targets.contains(&target));
	for (command, file) in asset.into_iter().flat_map(|asset| &asset.files) {
		let path = install_dir.join(file);
		let link = install_dir.join(link_path(command, file));
		// some archives do not store the permission
		let result = make_executable(&path).and_then(|()| match is_same_file(&path, &link) {
			Ok(true) => Ok(()),
			// a changed lock can point the command to another file
			Ok(false) => std::fs::remove_file(&link).and_then(|()| std::fs::hard_link(&path, &link)),
			// the link does not exist yet
			Err(_) => std::fs::hard_link(&path, &link), // windows symlinks need extra rights
		});
		result.map_err(|source| AquaError::Link {
			command: command.clone(),
			file: file.clone(),
			source,
		})?;
	}
	Ok(())
}

// the link sits next to the file and keeps its extension
pub(crate) fn link_path(command: &str, file: &str) -> PathBuf {
	let ext = [".exe", ".bat", ".cmd"].into_iter().find(|ext| file.ends_with(ext)).unwrap_or_default();
	Path::new(file).with_file_name(format!("{command}{ext}"))
}

pub(crate) struct AquaOptions {
	github: GithubOptions,
	raw_url: Url,
}

impl AquaOptions {
	pub(crate) fn from_process() -> Self {
		Self {
			github: GithubOptions::from_process(),
			..Self::default()
		}
	}
}

impl Default for AquaOptions {
	fn default() -> Self {
		Self {
			github: GithubOptions::default(),
			raw_url: Url::parse("https://raw.githubusercontent.com").expect("default url is valid"),
		}
	}
}

struct AquaClient {
	http: Client,
	github: GithubClient,
	options: AquaOptions,
	resolutions_dir: PathBuf,
}

impl AquaClient {
	fn new(http: Client, options: AquaOptions, data_dir: &Path) -> Self {
		Self {
			github: GithubClient::new(http.clone(), options.github.clone()),
			http,
			options,
			resolutions_dir: data_dir.join("resolutions"),
		}
	}

	async fn registry(&self) -> Result<String, AquaError> {
		let release = self.github.latest_release(REGISTRY_REPO).await?;
		let release: GithubRelease = serde_json::from_str(&release).map_err(GithubError::from)?;
		let path = self.resolutions_dir.join(format!("aqua_registry_{}.yaml", tag_component(&release.tag_name)));
		if let Ok(registry) = tokio::fs::read_to_string(&path).await {
			return Ok(registry);
		}
		let registry = self._download_registry(&release.tag_name).await?;
		let task = tokio::task::spawn_blocking(move || match _save_registry(&path, &registry) {
			Ok(()) => Ok(registry),
			Err(source) => Err(AquaError::Save { path, source }),
		});
		task.await?
	}

	async fn _download_registry(&self, tag: &str) -> Result<String, AquaError> {
		let mut url = self.options.raw_url.clone();
		url
			.path_segments_mut()
			.expect("raw_url allows a path")
			.pop_if_empty()
			.extend(REGISTRY_REPO.split('/'))
			.extend([tag, "registry.yaml"]);
		self.text(url).await
	}

	async fn text(&self, url: Url) -> Result<String, AquaError> {
		let response = self.http.get(url.clone()).send().await?;
		let status = response.status();
		if !status.is_success() {
			return Err(AquaError::Status { url, status });
		}
		Ok(response.text().await?)
	}
}

fn _save_registry(path: &Path, registry: &str) -> io::Result<()> {
	let dir = path.parent().expect("registry path has a parent");
	std::fs::create_dir_all(dir)?;
	let mut temp = tempfile::NamedTempFile::new_in(dir)?;
	temp.write_all(registry.as_bytes())?;
	temp.as_file().sync_all()?;
	temp.persist(path)?;
	// older releases are never read again
	for entry in std::fs::read_dir(dir)?.flatten() {
		let old = entry.path();
		let name = entry.file_name();
		if old != path && name.to_str().is_some_and(|name| name.starts_with("aqua_registry_") && name.ends_with(".yaml")) {
			let _ = std::fs::remove_file(old);
		}
	}
	Ok(())
}

#[derive(Debug)]
pub(crate) enum AquaError {
	Github(GithubError),
	Http(reqwest::Error),
	Task(JoinError),
	Parse(AquaRegistryError),
	Package(AquaPackageError),
	Status { url: Url, status: StatusCode },
	Save { path: PathBuf, source: io::Error },
	NoPackage(String),
	NoMatchingVersion { name: String, version: String },
	NoAsset { name: String, version: String },
	UnsupportedPrivate(String),
	UnsupportedLatest(String),
	UnsupportedPrefix { name: String, version: String },
	UnsupportedLink { name: String, command: String },
	UnsupportedFiles(String),
	Link { command: String, file: String, source: io::Error },
}

impl From<GithubError> for AquaError {
	fn from(error: GithubError) -> Self {
		Self::Github(error)
	}
}

impl From<reqwest::Error> for AquaError {
	fn from(error: reqwest::Error) -> Self {
		Self::Http(error)
	}
}

impl From<JoinError> for AquaError {
	fn from(error: JoinError) -> Self {
		Self::Task(error)
	}
}

impl From<AquaRegistryError> for AquaError {
	fn from(error: AquaRegistryError) -> Self {
		Self::Parse(error)
	}
}

impl From<AquaPackageError> for AquaError {
	fn from(error: AquaPackageError) -> Self {
		Self::Package(error)
	}
}

impl fmt::Display for AquaError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Github(error) => write!(f, "aqua github lookup failed:\n{error}"),
			Self::Http(error) => write!(f, "aqua download failed:\n{error}"),
			Self::Task(error) => write!(f, "aqua registry task failed:\n{error}"),
			Self::Parse(error) => write!(f, "aqua registry parse failed:\n{error}"),
			Self::Package(error) => write!(f, "{error}"),
			Self::Status { url, status } => write!(f, "'{url}' returned {status}"),
			Self::Save { path, source } => write!(f, "failed to save the aqua registry to {}:\n{source}", path.display()),
			Self::NoPackage(name) => write!(f, "no package '{name}' in the aqua registry"),
			Self::NoMatchingVersion { name, version } => write!(f, "no version of '{name}' found matching '{version}'"),
			Self::NoAsset { name, version } => write!(f, "no compatible asset for '{name}' at version '{version}'"),
			Self::UnsupportedPrivate(name) => write!(f, "'{name}' is a private package, which is not supported"),
			Self::UnsupportedLatest(name) => write!(f, "'{name}' has no github versions to pick the latest from, use an exact version such as '=1.2.3'"),
			Self::UnsupportedPrefix { name, version } => write!(f, "version '{version}' of '{name}' is not exact, use 'latest' or '={version}'"),
			Self::UnsupportedLink { name, command } => write!(f, "'{name}' links command '{command}' under another name, which is not supported"),
			Self::UnsupportedFiles(name) => write!(f, "'{name}' lists several files or a folder for a download that is a single file"),
			Self::Link { command, file, source } => write!(f, "failed to link command '{command}' to '{file}':\n{source}"),
		}
	}
}

impl std::error::Error for AquaError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		match self {
			Self::Github(error) => Some(error),
			Self::Http(error) => Some(error),
			Self::Task(error) => Some(error),
			Self::Parse(error) => Some(error),
			Self::Package(error) => Some(error),
			Self::Status { .. } => None,
			Self::Save { source, .. } => Some(source),
			Self::NoPackage(_) => None,
			Self::NoMatchingVersion { .. } => None,
			Self::NoAsset { .. } => None,
			Self::UnsupportedPrivate(_) => None,
			Self::UnsupportedLatest(_) => None,
			Self::UnsupportedPrefix { .. } => None,
			Self::UnsupportedLink { .. } => None,
			Self::UnsupportedFiles(_) => None,
			Self::Link { source, .. } => Some(source),
		}
	}
}

#[cfg(test)]
mod tests {
	use wiremock::matchers::{method, path};
	use wiremock::{Mock, MockServer, ResponseTemplate};

	use super::*;
	use crate::backend::_fixtures::{http, read_or_record};

	const REGISTRY_TAG: &str = "v4.610.0";

	pub(super) fn _backend(server: &MockServer, data_dir: &Path) -> AquaBackend {
		let url: Url = server.uri().parse().unwrap();
		let options = AquaOptions {
			github: GithubOptions::default().with_api_url(Some(&url)),
			raw_url: url,
		};
		AquaBackend::new(http(), options, data_dir)
	}

	pub(super) fn _identity(name: &str, requested: &str) -> AquaIdentity {
		AquaIdentity {
			name: name.to_owned(),
			vars: BTreeMap::new(),
			requested: Version::parse(requested),
		}
	}

	pub(super) async fn _snapshot_registry() -> String {
		let client = AquaClient::new(http(), AquaOptions::default(), Path::new("unused"));
		let name = format!("aqua_registry_{REGISTRY_TAG}.yaml");
		read_or_record(&name, || client._download_registry(REGISTRY_TAG)).await
	}

	async fn _mount_registry(server: &MockServer, tag: &str, registry: &str) {
		let github = GithubClient::client();
		let release = serde_json::json!({ "tag_name": tag, "draft": false, "prerelease": false, "assets": [] });
		let release = ResponseTemplate::new(200).set_body_json(release);
		github.mock_latest_release(REGISTRY_REPO, release).mount(server).await;
		Mock::given(method("GET"))
			.and(path(format!("/{REGISTRY_REPO}/{tag}/registry.yaml")))
			.respond_with(ResponseTemplate::new(200).set_body_string(registry))
			.expect(1)
			.mount(server)
			.await;
	}

	#[tokio::test]
	async fn resolves_github_release() {
		let server = MockServer::start().await;
		let temp = tempfile::tempdir().unwrap();
		_mount_registry(&server, REGISTRY_TAG, &_snapshot_registry().await).await;
		let github = GithubClient::client();
		let body = github.snapshot_latest_release("cli/cli").await;
		let response = ResponseTemplate::new(200).set_body_string(&body);
		github.mock_latest_release("cli/cli", response.clone()).mount(&server).await;
		github.mock_release_by_tag("cli/cli", "v2.103.3", response).expect(1).mount(&server).await;
		let release: GithubRelease = serde_json::from_str(&body).unwrap();
		#[rustfmt::skip]
		let cases: [(&str, &[LockTarget], ArchiveFormat, &str); 6] = [
			("linux_amd64.tar.gz", &[LockTarget::X86_64LinuxGnu, LockTarget::X86_64LinuxMusl], ArchiveFormat::TarGz, "gh_2.103.3_linux_amd64/bin/gh"),
			("linux_arm64.tar.gz", &[LockTarget::Aarch64LinuxGnu, LockTarget::Aarch64LinuxMusl], ArchiveFormat::TarGz, "gh_2.103.3_linux_arm64/bin/gh"),
			("macOS_amd64.zip", &[LockTarget::X86_64Macos], ArchiveFormat::Zip, "gh_2.103.3_macOS_amd64/bin/gh"),
			("macOS_arm64.zip", &[LockTarget::Aarch64Macos], ArchiveFormat::Zip, "gh_2.103.3_macOS_arm64/bin/gh"),
			("windows_amd64.zip", &[LockTarget::X86_64WindowsMsvc], ArchiveFormat::Zip, "bin/gh.exe"),
			("windows_arm64.zip", &[LockTarget::Aarch64WindowsMsvc], ArchiveFormat::Zip, "bin/gh.exe"),
		];
		let mut assets = Vec::new();
		for (platform, targets, format, file) in cases {
			let name = format!("gh_2.103.3_{platform}");
			let asset = release.assets.iter().find(|asset| asset.name == name).unwrap();
			assets.push(AquaAsset {
				targets: targets.to_vec(),
				url: format!("https://github.com/cli/cli/releases/download/v2.103.3/{name}"),
				size: Some(asset.size),
				format,
				integrity: asset.digest.clone().unwrap(),
				files: BTreeMap::from([("gh".to_owned(), file.to_owned())]),
			});
		}
		let identity = _identity("cli/cli", "latest");
		let lock = _backend(&server, temp.path()).resolve(&identity).await.unwrap();
		let version = "v2.103.3".to_owned();
		assert_eq!(lock, AquaLock { identity, version, assets });
		server.verify().await;
	}

	#[tokio::test]
	async fn resolves_http_package() {
		let server = MockServer::start().await;
		let temp = tempfile::tempdir().unwrap();
		// send the terraform downloads to the mock server
		let registry = _snapshot_registry().await;
		_mount_registry(&server, REGISTRY_TAG, &registry.replace("https://releases.hashicorp.com", &server.uri())).await;
		let github = GithubClient::client();
		let body = github.snapshot_latest_release("hashicorp/terraform").await;
		let response = ResponseTemplate::new(200).set_body_string(body);
		github.mock_latest_release("hashicorp/terraform", response.clone()).mount(&server).await;
		// the release has no downloads so it must not be requested
		let release = github.mock_release_by_tag("hashicorp/terraform", "v1.17.3", response);
		release.expect(0).mount(&server).await;
		let cases: [(&str, &[LockTarget], &str); 5] = [
			("linux_amd64", &[LockTarget::X86_64LinuxGnu, LockTarget::X86_64LinuxMusl], "terraform"),
			("linux_arm64", &[LockTarget::Aarch64LinuxGnu, LockTarget::Aarch64LinuxMusl], "terraform"),
			("darwin_amd64", &[LockTarget::X86_64Macos], "terraform"),
			("darwin_arm64", &[LockTarget::Aarch64Macos], "terraform"),
			("windows_amd64", &[LockTarget::X86_64WindowsMsvc], "terraform.exe"),
		];
		let mut checksums = String::new();
		let mut assets = Vec::new();
		for (index, (platform, targets, file)) in cases.into_iter().enumerate() {
			let digest = index.to_string().repeat(64);
			let name = format!("terraform_1.17.3_{platform}.zip");
			checksums += &format!("{digest}  {name}\n");
			assets.push(AquaAsset {
				targets: targets.to_vec(),
				url: format!("{}/terraform/1.17.3/{name}", server.uri()),
				size: None,
				format: ArchiveFormat::Zip,
				integrity: format!("sha256:{digest}"),
				files: BTreeMap::from([("terraform".to_owned(), file.to_owned())]),
			});
		}
		Mock::given(method("GET"))
			.and(path("/terraform/1.17.3/terraform_1.17.3_SHA256SUMS"))
			.respond_with(ResponseTemplate::new(200).set_body_string(checksums))
			.expect(1)
			.mount(&server)
			.await;
		let identity = _identity("hashicorp/terraform", "latest");
		let lock = _backend(&server, temp.path()).resolve(&identity).await.unwrap();
		let version = "v1.17.3".to_owned();
		assert_eq!(lock, AquaLock { identity, version, assets });
		server.verify().await;
	}

	#[tokio::test]
	async fn downloads_registry_once() {
		let server = MockServer::start().await;
		let temp = tempfile::tempdir().unwrap();
		let resolutions_dir = temp.path().join("resolutions");
		std::fs::create_dir(&resolutions_dir).unwrap();
		std::fs::write(resolutions_dir.join("github_cli_cli.toml"), "").unwrap();
		for tag in ["v1.0.0", "v1.1.0"] {
			server.reset().await;
			_mount_registry(&server, tag, tag).await;
			for _ in 0..2 {
				let backend = _backend(&server, temp.path());
				assert_eq!(backend.client.registry().await.unwrap(), tag);
			}
			server.verify().await;
		}
		// must only remove outdated registries
		let entries = std::fs::read_dir(&resolutions_dir).unwrap();
		let mut files: Vec<_> = entries.map(|entry| entry.unwrap().file_name()).collect();
		files.sort();
		assert_eq!(files, ["aqua_registry_1.1.0.yaml", "github_cli_cli.toml"]);
	}
}

#[cfg(test)]
mod github_tests {
	use indoc::{formatdoc, indoc};
	use wiremock::{MockServer, ResponseTemplate};

	use super::tests::{_backend, _identity};
	use super::*;

	fn _magika_registry(fields: &str) -> AquaRegistry {
		let registry = formatdoc! {"
		packages:
		  - type: github_release
		    repo_owner: google
		    repo_name: magika
		    {fields}
		"};
		AquaRegistry::parse(&registry).unwrap()
	}

	// the package names no repository so its versions cannot be checked
	fn _mergiraf_registry() -> AquaRegistry {
		let registry = indoc! {"
		packages:
		  - type: http
		    name: codeberg.org/mergiraf/mergiraf
		    url: https://codeberg.org/mergiraf/mergiraf/releases/download/{{.Version}}/mergiraf.zip
		"};
		AquaRegistry::parse(registry).unwrap()
	}

	#[tokio::test]
	async fn selects_latest_version() {
		let server = MockServer::start().await;
		let github = GithubClient::client();
		let latest = github.snapshot_latest_release("google/magika").await;
		let latest = ResponseTemplate::new(200).set_body_string(latest);
		github.mock_latest_release("google/magika", latest).mount(&server).await;
		let releases = github.snapshot_releases("google/magika", 1).await;
		let releases = ResponseTemplate::new(200).set_body_string(releases);
		github.mock_releases("google/magika", 1, releases).mount(&server).await;
		let tags = github.snapshot_tags("google/magika", 1).await;
		let tags = ResponseTemplate::new(200).set_body_string(tags);
		github.mock_tags("google/magika", 1, tags).mount(&server).await;
		let cases = [
			("", "cli/v1.1.0"),
			("version_prefix: python-", "python-v1.0.2"), // the latest release is of another tool
			("version_source: github_tag", "cli/v1.1.0"), // the first tag is v0.5.0 and cli/v2.0.0 only has prereleases
			("version_prefix: python-\n    version_source: github_tag", "python-v1.0.3"), // this tag has no release
		];
		let backend = _backend(&server, Path::new("unused"));
		let identity = _identity("google/magika", "latest");
		for (fields, expected) in cases {
			let registry = _magika_registry(fields);
			let view = AquaPackageView::new(registry.package("google/magika").unwrap());
			let version = backend._select_version(&identity, &view).await;
			assert_eq!(version.unwrap(), expected, "{fields}");
		}
		// matches rc1 to rc3, which are prereleases and never selected as latest
		let registry = _magika_registry("version_prefix: python-v0.6.1-rc");
		let view = AquaPackageView::new(registry.package("google/magika").unwrap());
		let error = backend._select_version(&identity, &view).await.err().unwrap();
		assert!(matches!(error, AquaError::NoMatchingVersion { .. }), "{error}");
	}

	#[tokio::test]
	async fn selects_exact_version() {
		let server = MockServer::start().await;
		let github = GithubClient::client();
		for tag in ["v0.5.0", "1.0.0"] {
			github.mock_tag("google/magika", tag, ResponseTemplate::new(200)).mount(&server).await;
		}
		let backend = _backend(&server, Path::new("unused"));
		let registry = _magika_registry("");
		let view = AquaPackageView::new(registry.package("google/magika").unwrap());
		let cases = [("=v0.5.0", "v0.5.0"), ("=0.5.0", "v0.5.0"), ("=v1.0.0", "1.0.0")];
		for (requested, expected) in cases {
			let version = backend._select_version(&_identity("google/magika", requested), &view).await;
			assert_eq!(version.unwrap(), expected, "{requested}");
		}
		let error = backend._select_version(&_identity("google/magika", "=9.9.9"), &view).await.err().unwrap();
		assert!(matches!(error, AquaError::NoMatchingVersion { .. }), "{error}");
		let error = backend._select_version(&_identity("google/magika", "1.0"), &view).await.err().unwrap();
		assert!(matches!(error, AquaError::UnsupportedPrefix { .. }), "{error}");
		let registry = _mergiraf_registry();
		let name = "codeberg.org/mergiraf/mergiraf";
		let view = AquaPackageView::new(registry.package(name).unwrap());
		let version = backend._select_version(&_identity(name, "=v0.20.0"), &view).await;
		assert_eq!(version.unwrap(), "v0.20.0");
		let error = backend._select_version(&_identity(name, "latest"), &view).await.err().unwrap();
		assert!(matches!(error, AquaError::UnsupportedLatest(_)), "{error}");
	}
}

#[cfg(test)]
mod asset_tests {
	use indoc::formatdoc;
	use wiremock::matchers::{method, path};
	use wiremock::{Mock, MockServer, ResponseTemplate};

	use super::tests::{_backend, _identity, _snapshot_registry};
	use super::*;

	fn _select(fields: &str) -> Result<(), AquaError> {
		let registry = formatdoc! {"
		packages:
		  - type: github_release
		    repo_owner: o
		    repo_name: r
		    asset: r
		    {fields}
		"};
		let registry = AquaRegistry::parse(&registry).unwrap();
		let identity = _identity("o/r", "latest");
		for (_, asset) in _select_assets(&identity, AquaPackageView::new(registry.package("o/r").unwrap()), "v1.0.0")? {
			_files(&identity.name, &_format(asset.format), &asset.files)?;
		}
		Ok(())
	}

	#[tokio::test]
	async fn selects_assets_by_libc() {
		let registry = AquaRegistry::parse(&_snapshot_registry().await).unwrap();
		let identity = _identity("tailwindlabs/tailwindcss", "latest");
		let view = AquaPackageView::new(registry.package(&identity.name).unwrap());
		let assets = _select_assets(&identity, view, "v4.3.5").unwrap();
		let assets: Vec<_> = assets.iter().map(|(target, asset)| (*target, asset.name.as_str())).collect();
		let expected = [
			(LockTarget::X86_64LinuxGnu, "tailwindcss-linux-x64"),
			(LockTarget::Aarch64LinuxGnu, "tailwindcss-linux-arm64"),
			(LockTarget::X86_64LinuxMusl, "tailwindcss-linux-x64-musl"),
			(LockTarget::Aarch64LinuxMusl, "tailwindcss-linux-arm64-musl"),
			(LockTarget::X86_64Macos, "tailwindcss-macos-x64"),
			(LockTarget::Aarch64Macos, "tailwindcss-macos-arm64"),
			(LockTarget::X86_64WindowsMsvc, "tailwindcss-windows-x64.exe"),
			(LockTarget::Aarch64WindowsMsvc, "tailwindcss-windows-x64.exe"),
		];
		assert_eq!(assets, expected);
	}

	#[tokio::test]
	async fn separates_assets_by_file() {
		let server = MockServer::start().await;
		// send the maven checksum file to the mock server
		let registry = _snapshot_registry().await.replace("https://archive.apache.org", &server.uri());
		let github = GithubClient::client();
		github.mock_tag("apache/maven", "maven-3.10.3", ResponseTemplate::new(200)).mount(&server).await;
		let digest = "a".repeat(128);
		Mock::given(method("GET"))
			.and(path("/dist/maven/maven-3/3.10.3/binaries/apache-maven-3.10.3-bin.tar.gz.sha512"))
			.respond_with(ResponseTemplate::new(200).set_body_string(&digest))
			.mount(&server)
			.await;
		let backend = _backend(&server, Path::new("unused"));
		backend.registry.set(AquaRegistry::parse(&registry).unwrap()).unwrap();
		let lock = backend.resolve(&_identity("apache/maven", "=maven-3.10.3")).await.unwrap();
		let [unix, windows] = lock.assets.as_slice() else { panic!("{lock:?}") };
		let unix_targets = [
			LockTarget::X86_64LinuxGnu,
			LockTarget::Aarch64LinuxGnu,
			LockTarget::X86_64LinuxMusl,
			LockTarget::Aarch64LinuxMusl,
			LockTarget::X86_64Macos,
			LockTarget::Aarch64Macos,
		];
		assert_eq!(unix.url, windows.url);
		assert_eq!(unix.integrity, format!("sha512:{digest}"));
		assert_eq!(unix.files["mvn"], "apache-maven-3.10.3/bin/mvn");
		assert_eq!(windows.files["mvn"], "apache-maven-3.10.3/bin/mvn.cmd");
		assert_eq!(unix.targets, unix_targets);
		assert_eq!(windows.targets, [LockTarget::X86_64WindowsMsvc, LockTarget::Aarch64WindowsMsvc]);
	}

	#[test]
	fn rejects_unsupported_packages() {
		assert!(_select("format: raw").is_ok());
		assert!(matches!(_select("files: [{ name: r, link: other }]"), Err(AquaError::UnsupportedLink { .. })));
		let fields = "format: gz\n    files: [{ name: r }, { name: s }]"; // a gz holds one file
		assert!(matches!(_select(fields), Err(AquaError::UnsupportedFiles(_))));
		assert!(matches!(_select("format: pkg"), Err(AquaError::NoAsset { .. })));
		assert!(matches!(_select("private: true"), Err(AquaError::UnsupportedPrivate(_))));
		assert!(matches!(_select("supported_envs: [freebsd]"), Err(AquaError::NoAsset { .. })));
	}
}

#[cfg(test)]
mod checksum_tests {
	use wiremock::matchers::{method, path};
	use wiremock::{Mock, MockServer, ResponseTemplate};

	use super::tests::{_backend, _identity, _snapshot_registry};
	use super::*;

	async fn _resolve(server: &MockServer) -> Result<Vec<String>, AquaError> {
		// send the gogs checksum file to the mock server
		let registry = _snapshot_registry().await.replace("https://dl.gogs.io", &server.uri());
		let release = serde_json::json!({
			"tag_name": "v0.14.4",
			"draft": false,
			"prerelease": false,
			"assets": [
				{ "name": "gogs_v0.14.4_linux_amd64.tar.gz", "browser_download_url": "", "size": 1, "digest": null },
				{ "name": "gogs_v0.14.4_darwin_amd64.zip", "browser_download_url": "", "size": 2, "digest": format!("sha256:{}", "b".repeat(64)) },
			],
		});
		let release = ResponseTemplate::new(200).set_body_json(release);
		let github = GithubClient::client();
		github.mock_latest_release("gogs/gogs", release.clone()).mount(server).await;
		github.mock_release_by_tag("gogs/gogs", "v0.14.4", release).mount(server).await;
		let backend = _backend(server, Path::new("unused"));
		backend.registry.set(AquaRegistry::parse(&registry).unwrap()).unwrap();
		let lock = backend.resolve(&_identity("gogs/gogs", "latest")).await?;
		Ok(lock.assets.into_iter().map(|asset| asset.integrity).collect())
	}

	fn _mock_checksums(body: &str) -> Mock {
		Mock::given(method("GET"))
			.and(path("/0.14.4/checksum_sha256.txt"))
			.respond_with(ResponseTemplate::new(200).set_body_string(body))
	}

	#[tokio::test]
	async fn falls_back_to_checksum_files() {
		let server = MockServer::start().await;
		let cases = [
			("linux_amd64.tar.gz", "1", "1"),
			("linux_arm64.tar.gz", "2", "2"),
			("darwin_amd64.zip", "3", "b"), // the github digest takes priority
			("darwin_arm64.zip", "4", "4"),
			("windows_amd64.zip", "5", "5"),
			("windows_arm64.zip", "6", "6"),
		];
		let mut checksums = String::new();
		let mut expected = Vec::new();
		for (platform, file_digest, locked_digest) in cases {
			checksums += &format!("{}  gogs_v0.14.4_{platform}\n", file_digest.repeat(64));
			expected.push(format!("sha256:{}", locked_digest.repeat(64)));
		}
		_mock_checksums(&checksums).mount(&server).await;
		assert_eq!(_resolve(&server).await.unwrap(), expected);
	}

	#[tokio::test]
	async fn rejects_unusable_checksum_files() {
		let server = MockServer::start().await;
		let error = _resolve(&server).await.unwrap_err();
		assert!(matches!(error, AquaError::Status { .. }), "{error}");
		// the file does not list the linux download
		let checksums = format!("{}  other.zip\n", "a".repeat(64));
		_mock_checksums(&checksums).mount(&server).await;
		let error = _resolve(&server).await.unwrap_err();
		assert!(matches!(error, AquaError::Package(AquaPackageError::Checksum(_))), "{error}");
	}
}

#[cfg(test)]
mod unit_tests {
	use super::tests::_identity;
	use super::*;
	use crate::backend::_fixtures::aqua_lock;

	#[test]
	fn separates_install_paths_by_vars() {
		let mut lock = AquaLock {
			identity: _identity("owner/my-tool.js", "latest"),
			version: "v1.0.0".to_owned(),
			assets: Vec::new(),
		};
		assert_eq!(install_path(&lock), PathBuf::from("aqua_owner_my_tool_js/1.0.0"));
		// the hash is the start of the sha256 of {"channel":"stable"}
		lock.identity.vars = BTreeMap::from([("channel".to_owned(), "stable".to_owned())]);
		assert_eq!(install_path(&lock), PathBuf::from("aqua_owner_my_tool_js/1.0.0_c0bcedbf"));
	}

	#[test]
	fn names_link_paths_by_command() {
		let cases = [
			("tool", "tool", "tool"),
			("tool", "bin/tool-v1.2.3", "bin/tool"),
			("tool", "bin/tool-v1.2.3.exe", "bin/tool.exe"),
			("tool", "bin/run.cmd", "bin/tool.cmd"),
		];
		for (command, file, expected) in cases {
			assert_eq!(link_path(command, file), PathBuf::from(expected));
		}
	}

	#[test]
	fn links_commands_to_files() {
		let target = LockTarget::X86_64LinuxGnu;
		// tool exists and a link is created for toolx
		let cases = [("bin/tool", "bin/toolx"), ("bin/tool.exe", "bin/toolx.exe")];
		for (path, link_path) in cases {
			let dir = tempfile::tempdir().unwrap();
			std::fs::create_dir(dir.path().join("bin")).unwrap();
			let lock = aqua_lock("owner/tool", &[("tool", path), ("toolx", path)]);
			// linking fails while the file is missing
			assert!(!has_links(&lock, dir.path(), target));
			assert!(matches!(create_links(&lock, dir.path(), target), Err(AquaError::Link { .. })));
			std::fs::write(dir.path().join(path), b"binary").unwrap();
			// the first run creates the link and the second run keeps it
			for _ in 0..2 {
				create_links(&lock, dir.path(), target).unwrap();
				assert_eq!(std::fs::read(dir.path().join(link_path)).unwrap(), b"binary");
				assert_eq!(std::fs::read_dir(dir.path().join("bin")).unwrap().count(), 2);
				assert!(has_links(&lock, dir.path(), target));
			}
		}
	}
}
