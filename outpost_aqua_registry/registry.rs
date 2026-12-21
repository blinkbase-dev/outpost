use std::collections::{BTreeMap, HashMap};
use std::fmt;

use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_saphyr::{Budget, Options};

#[derive(Debug, Deserialize)]
pub struct AquaRegistry {
	packages: Vec<AquaPackage>,
	#[serde(skip)]
	names: HashMap<String, usize>,
}

impl AquaRegistry {
	pub fn parse(yaml: &str) -> Result<Self, AquaRegistryError> {
		// the standard registry holds about 240k nodes so the default budget of 250k is too tight
		let mut budget = Budget::default();
		budget.max_events *= 5;
		budget.max_nodes *= 5;
		let mut options = Options::default();
		options.budget = Some(budget);
		let mut registry: Self = serde_saphyr::from_str_with_options(yaml, options)?;
		registry.index_names();
		Ok(registry)
	}

	pub fn package(&self, name: &str) -> Option<&AquaPackage> {
		self.names.get(name).map(|&index| &self.packages[index])
	}

	// a name or alias belongs to the first package that claims it, and a package whose name is taken
	// drops its aliases too
	fn index_names(&mut self) {
		for (index, package) in self.packages.iter().enumerate() {
			let Some(name) = package.name() else { continue };
			if self.names.contains_key(&name) {
				continue;
			}
			self.names.insert(name, index);
			for alias in package.aliases.iter().filter(|alias| !alias.name.is_empty()) {
				self.names.entry(alias.name.clone()).or_insert(index);
			}
		}
	}
}

#[derive(Debug, Deserialize)]
pub struct AquaPackage {
	pub(crate) r#type: AquaPackageType,
	pub(crate) name: Option<String>,
	#[serde(default)]
	pub(crate) aliases: Vec<AquaAlias>,
	pub(crate) host: Option<String>,
	pub(crate) repo_owner: Option<String>,
	pub(crate) repo_name: Option<String>,
	pub(crate) asset: Option<String>,
	pub(crate) url: Option<String>,
	pub(crate) path: Option<String>,
	pub(crate) files: Option<Vec<AquaFile>>,
	pub(crate) format: Option<String>,
	pub(crate) append_ext: Option<bool>,
	pub(crate) replacements: Option<BTreeMap<String, String>>,
	pub(crate) vars: Option<Vec<AquaVar>>,
	pub(crate) format_overrides: Option<Vec<AquaFormatOverride>>,
	pub(crate) overrides: Option<Vec<AquaOverride>>,
	pub(crate) version_constraint: Option<String>,
	pub(crate) version_overrides: Option<Vec<AquaVersionOverride>>,
	pub(crate) supported_envs: Option<Vec<String>>,
	pub(crate) rosetta2: Option<bool>,
	pub(crate) windows_arm_emulation: Option<bool>,
	pub(crate) version_filter: Option<String>,
	pub(crate) version_prefix: Option<String>,
	pub(crate) version_source: Option<AquaVersionSource>,
	pub(crate) go_version_path: Option<String>,
	pub(crate) complete_windows_ext: Option<bool>,
	pub(crate) windows_ext: Option<String>,
	pub(crate) checksum: Option<AquaChecksum>,
	pub(crate) private: Option<bool>,
	pub(crate) no_asset: Option<bool>,
	#[serde(default, rename = "search_words")]
	_search_words: IgnoredAny,
	#[serde(default, rename = "link")]
	_link: IgnoredAny,
	#[serde(default, rename = "description")]
	_description: IgnoredAny,
	#[serde(default, rename = "cosign")]
	_cosign: IgnoredAny,
	#[serde(default, rename = "slsa_provenance")]
	_slsa_provenance: IgnoredAny,
	#[serde(default, rename = "minisign")]
	_minisign: IgnoredAny,
	#[serde(default, rename = "packslip")]
	_packslip: IgnoredAny,
	#[serde(default, rename = "github_artifact_attestations")]
	_github_artifact_attestations: IgnoredAny,
	#[serde(default, rename = "error_message")]
	_error_message: IgnoredAny,
	#[serde(default, rename = "crate")]
	_crate: IgnoredAny,
	#[serde(default, rename = "cargo")]
	_cargo: IgnoredAny,
	#[serde(default, rename = "build")]
	_build: IgnoredAny,
}

impl AquaPackage {
	// packages without a name are named after their repository, prefixed with the instance for
	// forgejo, gitea and gitlab
	fn name(&self) -> Option<String> {
		if let Some(name) = _empty_as_none(self.name.as_deref()) {
			return Some(name.to_owned());
		}
		let (repo_owner, repo_name) = (_empty_as_none(self.repo_owner.as_deref())?, _empty_as_none(self.repo_name.as_deref())?);
		Some(match self._host() {
			Some(host) => format!("{host}/{repo_owner}/{repo_name}"),
			None => format!("{repo_owner}/{repo_name}"),
		})
	}

	// return the forge instance that hosts the package, or none for any other package type
	fn _host(&self) -> Option<&str> {
		match self.r#type {
			AquaPackageType::ForgejoRelease | AquaPackageType::GiteaRelease => _empty_as_none(self.host.as_deref()),
			AquaPackageType::GitlabRelease => _empty_as_none(self.host.as_deref()).or(Some("gitlab.com")),
			_ => None,
		}
	}
}

// aqua treats an empty string field as unset
pub(crate) fn _empty_as_none<'a>(value: impl Into<Option<&'a str>>) -> Option<&'a str> {
	value.into().filter(|value| !value.is_empty())
}

// an unknown value only fails the package that uses it, so a newer registry still parses
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AquaPackageType {
	Cargo,
	ForgejoRelease,
	GiteaRelease,
	GithubArchive,
	GithubContent,
	GithubRelease,
	GitlabRelease,
	GoBuild,
	GoInstall,
	Http,
	#[serde(other)]
	Unknown,
}

impl fmt::Display for AquaPackageType {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(match self {
			Self::Cargo => "cargo",
			Self::ForgejoRelease => "forgejo_release",
			Self::GiteaRelease => "gitea_release",
			Self::GithubArchive => "github_archive",
			Self::GithubContent => "github_content",
			Self::GithubRelease => "github_release",
			Self::GitlabRelease => "gitlab_release",
			Self::GoBuild => "go_build",
			Self::GoInstall => "go_install",
			Self::Http => "http",
			Self::Unknown => "unknown",
		})
	}
}

#[derive(Debug, Deserialize)]
pub(crate) struct AquaAlias {
	pub(crate) name: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct AquaFile {
	pub(crate) name: String,
	pub(crate) src: Option<String>,
	pub(crate) link: Option<String>,
	pub(crate) hard: Option<bool>,
	#[serde(default, rename = "dir")]
	_dir: IgnoredAny,
}

#[derive(Debug, Deserialize)]
pub(crate) struct AquaVar {
	pub(crate) name: String,
	pub(crate) required: Option<bool>,
	pub(crate) default: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct AquaFormatOverride {
	pub(crate) goos: String,
	pub(crate) format: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct AquaOverride {
	pub(crate) goos: Option<String>,
	pub(crate) goarch: Option<String>,
	pub(crate) envs: Option<Vec<String>>,
	pub(crate) variants: Option<Vec<AquaVariant>>,
	pub(crate) r#type: Option<AquaPackageType>,
	pub(crate) host: Option<String>,
	pub(crate) asset: Option<String>,
	pub(crate) url: Option<String>,
	pub(crate) path: Option<String>,
	pub(crate) files: Option<Vec<AquaFile>>,
	pub(crate) format: Option<String>,
	pub(crate) append_ext: Option<bool>,
	pub(crate) replacements: Option<BTreeMap<String, String>>,
	pub(crate) vars: Option<Vec<AquaVar>>,
	pub(crate) complete_windows_ext: Option<bool>,
	pub(crate) windows_ext: Option<String>,
	pub(crate) checksum: Option<AquaChecksum>,
	#[serde(default, rename = "go_version_path")]
	_go_version_path: IgnoredAny,
	#[serde(default, rename = "cosign")]
	_cosign: IgnoredAny,
	#[serde(default, rename = "slsa_provenance")]
	_slsa_provenance: IgnoredAny,
	#[serde(default, rename = "minisign")]
	_minisign: IgnoredAny,
	#[serde(default, rename = "packslip")]
	_packslip: IgnoredAny,
	#[serde(default, rename = "github_artifact_attestations")]
	_github_artifact_attestations: IgnoredAny,
	#[serde(default, rename = "crate")]
	_crate: IgnoredAny,
	#[serde(default, rename = "cargo")]
	_cargo: IgnoredAny,
}

#[derive(Debug, Deserialize)]
pub(crate) struct AquaVariant {
	pub(crate) key: String,
	pub(crate) value: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct AquaChecksum {
	pub(crate) r#type: Option<AquaChecksumType>,
	pub(crate) asset: Option<String>,
	pub(crate) url: Option<String>,
	pub(crate) file_format: Option<AquaChecksumFileFormat>,
	pub(crate) algorithm: Option<AquaChecksumAlgorithm>,
	pub(crate) pattern: Option<AquaChecksumPattern>,
	pub(crate) enabled: Option<bool>,
	pub(crate) replacements: Option<BTreeMap<String, String>>,
	#[serde(default, rename = "cosign")]
	_cosign: IgnoredAny,
	#[serde(default, rename = "minisign")]
	_minisign: IgnoredAny,
	#[serde(default, rename = "github_artifact_attestations")]
	_github_artifact_attestations: IgnoredAny,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AquaChecksumType {
	ForgejoRelease,
	GiteaRelease,
	GithubRelease,
	GitlabRelease,
	Http,
	#[serde(other)]
	Unknown,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AquaChecksumFileFormat {
	Raw,
	Regexp,
	#[serde(other)]
	Unknown,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AquaChecksumAlgorithm {
	Md5,
	Sha1,
	Sha256,
	Sha512,
	#[serde(other)]
	Unknown,
}

#[derive(Clone, Debug, Deserialize)]
pub struct AquaChecksumPattern {
	pub checksum: String,
	pub file: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct AquaVersionOverride {
	pub(crate) r#type: Option<AquaPackageType>,
	pub(crate) host: Option<String>,
	pub(crate) repo_owner: Option<String>,
	pub(crate) repo_name: Option<String>,
	pub(crate) asset: Option<String>,
	pub(crate) url: Option<String>,
	pub(crate) path: Option<String>,
	pub(crate) files: Option<Vec<AquaFile>>,
	pub(crate) format: Option<String>,
	pub(crate) append_ext: Option<bool>,
	pub(crate) replacements: Option<BTreeMap<String, String>>,
	pub(crate) vars: Option<Vec<AquaVar>>,
	pub(crate) format_overrides: Option<Vec<AquaFormatOverride>>,
	pub(crate) overrides: Option<Vec<AquaOverride>>,
	pub(crate) version_constraint: Option<String>,
	pub(crate) supported_envs: Option<Vec<String>>,
	pub(crate) rosetta2: Option<bool>,
	pub(crate) windows_arm_emulation: Option<bool>,
	pub(crate) version_filter: Option<String>,
	pub(crate) version_prefix: Option<String>,
	pub(crate) version_source: Option<AquaVersionSource>,
	pub(crate) go_version_path: Option<String>,
	pub(crate) complete_windows_ext: Option<bool>,
	pub(crate) windows_ext: Option<String>,
	pub(crate) checksum: Option<AquaChecksum>,
	pub(crate) no_asset: Option<bool>,
	pub(crate) error_message: Option<String>,
	#[serde(default, rename = "cosign")]
	_cosign: IgnoredAny,
	#[serde(default, rename = "slsa_provenance")]
	_slsa_provenance: IgnoredAny,
	#[serde(default, rename = "minisign")]
	_minisign: IgnoredAny,
	#[serde(default, rename = "packslip")]
	_packslip: IgnoredAny,
	#[serde(default, rename = "github_artifact_attestations")]
	_github_artifact_attestations: IgnoredAny,
	#[serde(default, rename = "crate")]
	_crate: IgnoredAny,
	#[serde(default, rename = "cargo")]
	_cargo: IgnoredAny,
	#[serde(default, rename = "build")]
	_build: IgnoredAny,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AquaVersionSource {
	GithubTag,
	#[serde(rename = "")]
	Empty,
	#[serde(other)]
	Unknown,
}

#[derive(Debug)]
pub enum AquaRegistryError {
	Parse(serde_saphyr::Error),
}

impl From<serde_saphyr::Error> for AquaRegistryError {
	fn from(error: serde_saphyr::Error) -> Self {
		Self::Parse(error)
	}
}

impl fmt::Display for AquaRegistryError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Parse(error) => write!(f, "aqua registry parse failed:\n{error}"),
		}
	}
}

impl std::error::Error for AquaRegistryError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		match self {
			Self::Parse(error) => Some(error),
		}
	}
}
