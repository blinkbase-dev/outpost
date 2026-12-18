use std::fmt;

use regex::regex;
use reqwest::Url;
use serde::{Deserialize, Serialize};

use super::version::{Version, deserialize_native};
use crate::backend::java::JavaDistribution;
use crate::backend::pypi;
use crate::backend::python::{self, PythonVariant, PythonX86_64Level};
use crate::backend::rust::RustProfile;
use crate::config::toml::empty_as_none;

#[derive(Debug, PartialEq)]
pub(crate) enum ToolSpec {
	Aqua(AquaSpec),
	Github(GithubSpec),
	Java(JavaSpec),
	Node(NodeSpec),
	Npm(NpmSpec),
	Python(PythonSpec),
	Pypi(PypiSpec),
	Rust(RustSpec),
}

impl ToolSpec {
	pub(crate) fn parse(spec: &str) -> Result<Self, ToolSpecError> {
		// an npm scope starts with @ so the version follows the next one
		let start = if spec.starts_with("npm:@") { "npm:@".len() } else { 0 };
		let (key, version) = match spec[start..].find('@') {
			Some(index) => (&spec[..start + index], Some(&spec[start + index + 1..])),
			None => (spec, None),
		};
		Ok(match ToolKey::parse(key).map_err(|error| ToolSpecError::Key { spec: spec.to_owned(), error })? {
			ToolKey::Aqua { name } => {
				let version = version
					.map(parse_aqua_version)
					.transpose()
					.map_err(|error| ToolSpecError::Version { spec: spec.to_owned(), error })?;
				Self::Aqua(AquaSpec { name, version })
			}
			ToolKey::Github { full_name } => {
				let (lane, version) = version
					.map(parse_github_version)
					.transpose()
					.map_err(|error| ToolSpecError::Version { spec: spec.to_owned(), error })?
					.unwrap_or_default();
				Self::Github(GithubSpec {
					full_name,
					lane: lane.to_owned(),
					version,
				})
			}
			ToolKey::Java => {
				let (distribution, version) = version
					.map(parse_java_version)
					.transpose()
					.map_err(|error| ToolSpecError::Version { spec: spec.to_owned(), error })?
					.map(|(distribution, version)| (Some(distribution), version))
					.unwrap_or_default();
				Self::Java(JavaSpec { distribution, version })
			}
			ToolKey::Node => {
				let version = version
					.map(parse_plain_version)
					.transpose()
					.map_err(|error| ToolSpecError::Version { spec: spec.to_owned(), error })?;
				Self::Node(NodeSpec { version })
			}
			ToolKey::Npm { name } => {
				let version = version
					.map(parse_native_version)
					.transpose()
					.map_err(|error| ToolSpecError::Version { spec: spec.to_owned(), error })?;
				Self::Npm(NpmSpec { name, version })
			}
			ToolKey::Python { variant } => {
				let version = version
					.map(parse_plain_version)
					.transpose()
					.map_err(|error| ToolSpecError::Version { spec: spec.to_owned(), error })?;
				Self::Python(PythonSpec { variant, version })
			}
			ToolKey::Pypi { name } => {
				let version = version
					.map(parse_native_version)
					.transpose()
					.map_err(|error| ToolSpecError::Version { spec: spec.to_owned(), error })?;
				Self::Pypi(PypiSpec { name, version })
			}
			ToolKey::Rust => {
				let version = version
					.map(parse_plain_version)
					.transpose()
					.map_err(|error| ToolSpecError::Version { spec: spec.to_owned(), error })?;
				Self::Rust(RustSpec { version })
			}
		})
	}

	// ignores parts the spec leaves out, such as the version, instead of comparing whole identities
	pub(crate) fn matches_loosely(&self, identity: &Identity) -> bool {
		match (self, identity) {
			(Self::Aqua(spec), Identity::Aqua(identity)) => spec.name == identity.name && spec.version.as_ref().is_none_or(|version| version == &identity.requested),
			(Self::Github(spec), Identity::Github(identity)) => {
				spec.full_name == identity.full_name
					&& (spec.lane == identity.lane || (spec.lane.is_empty() && spec.version.is_none()))
					&& spec.version.as_ref().is_none_or(|version| version == &identity.requested)
			}
			(Self::Java(spec), Identity::Java(identity)) => {
				spec.distribution.is_none_or(|distribution| distribution == identity.distribution)
					&& spec.version.as_ref().is_none_or(|version| version == &identity.requested)
			}
			(Self::Node(spec), Identity::Node(identity)) => spec.version.as_ref().is_none_or(|version| version == &identity.requested),
			(Self::Npm(spec), Identity::Npm(identity)) => spec.name == identity.name && spec.version.as_ref().is_none_or(|version| version == &identity.requested),
			(Self::Python(spec), Identity::Python(identity)) => {
				spec.variant == identity.variant && spec.version.as_ref().is_none_or(|version| version == &identity.requested)
			}
			(Self::Pypi(spec), Identity::Pypi(identity)) => spec.name == identity.name && spec.version.as_ref().is_none_or(|version| version == &identity.requested),
			(Self::Rust(spec), Identity::Rust(identity)) => spec.version.as_ref().is_none_or(|version| version == &identity.requested),
			_ => false,
		}
	}
}

#[derive(Debug, PartialEq)]
pub(crate) struct AquaSpec {
	name: String,
	version: Option<Version>,
}

#[derive(Debug, PartialEq)]
pub(crate) struct GithubSpec {
	full_name: String,
	lane: String,
	version: Option<Version>,
}

#[derive(Debug, PartialEq)]
pub(crate) struct JavaSpec {
	distribution: Option<JavaDistribution>,
	version: Option<Version>,
}

#[derive(Debug, PartialEq)]
pub(crate) struct NodeSpec {
	version: Option<Version>,
}

#[derive(Debug, PartialEq)]
pub(crate) struct NpmSpec {
	name: String,
	version: Option<Version>,
}

#[derive(Debug, PartialEq)]
pub(crate) struct PythonSpec {
	variant: PythonVariant,
	version: Option<Version>,
}

#[derive(Debug, PartialEq)]
pub(crate) struct PypiSpec {
	name: String,
	version: Option<Version>,
}

#[derive(Debug, PartialEq)]
pub(crate) struct RustSpec {
	version: Option<Version>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Identity {
	Aqua(AquaIdentity),
	Github(GithubIdentity),
	Java(JavaIdentity),
	Node(NodeIdentity),
	Npm(NpmIdentity),
	Python(PythonIdentity),
	Pypi(PypiIdentity),
	Rust(RustIdentity),
}

impl Identity {
	// one key per tool, shared by all its versions, variants and levels, so a shim name provided
	// by two families is a conflict
	pub(crate) fn family_key(&self) -> String {
		match self {
			Self::Aqua(identity) => format!("aqua:{}", identity.name),
			Self::Github(identity) => {
				let api_url = identity.api_url.as_ref().map_or("", Url::as_str);
				format!("github:{api_url}:{}@{}", identity.full_name, identity.lane)
			}
			Self::Java(_) => "core:java".to_owned(),
			Self::Node(_) => "core:node".to_owned(),
			Self::Npm(identity) => format!("npm:{}", identity.name),
			Self::Python(_) => "core:python".to_owned(),
			Self::Pypi(identity) => format!("pypi:{}", identity.name),
			Self::Rust(_) => "core:rust".to_owned(),
		}
	}

	// identifies a tool across versions only, so shim resolution reports a missing install only
	// when the same variant is installed at another version
	pub(crate) fn variant_key(&self) -> String {
		match self {
			Self::Java(identity) => format!("core:java@{}-", identity.distribution),
			Self::Python(identity) if identity.variant != PythonVariant::Default => format!("core:python+{}", identity.variant),
			_ => self.family_key(),
		}
	}

	pub(crate) fn install_prefix_matches(&self, other: &Self) -> bool {
		match (self, other) {
			(Self::Aqua(identity), Self::Aqua(other)) => identity.name == other.name,
			(Self::Github(identity), Self::Github(other)) => identity.api_url == other.api_url && identity.full_name == other.full_name,
			(Self::Java(_), Self::Java(_)) => true,
			(Self::Node(_), Self::Node(_)) => true,
			(Self::Npm(identity), Self::Npm(other)) => identity.name == other.name,
			(Self::Python(_), Self::Python(_)) => true,
			(Self::Pypi(identity), Self::Pypi(other)) => identity.name == other.name,
			(Self::Rust(_), Self::Rust(_)) => true,
			_ => false,
		}
	}
}

impl fmt::Display for Identity {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Aqua(identity) => write!(f, "aqua:{}@{}", identity.name, identity.requested),
			Self::Github(identity) => {
				write!(f, "github:{}@{}", identity.full_name, identity.requested.display_with_lane(&identity.lane))?;
				if let Some(url) = &identity.api_url {
					write!(f, " ({url})")?;
				}
				Ok(())
			}
			Self::Java(identity) => write!(f, "core:java@{}", identity.requested.display_with_lane(&format!("{}-", identity.distribution))),
			Self::Node(identity) => write!(f, "core:node@{}", identity.requested),
			Self::Npm(identity) => {
				write!(f, "npm:{}@{}", identity.name, identity.requested)?;
				if let Some(url) = identity.git.as_ref().or(identity.registry.as_ref()) {
					write!(f, " ({url})")?;
				}
				Ok(())
			}
			Self::Python(identity) => f.write_str(&python::display_name(identity.variant, Some(&identity.requested), identity.x86_64_level)),
			Self::Pypi(identity) => {
				write!(f, "pypi:{}@{}", identity.name, identity.requested)?;
				if let Some(url) = identity.git.as_ref().or(identity.index.as_ref()) {
					write!(f, " ({url})")?;
				}
				Ok(())
			}
			Self::Rust(identity) => write!(f, "core:rust@{}", identity.requested),
		}
	}
}

#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct AquaIdentity {
	pub(crate) name: String,
	pub(crate) requested: Version,
}

#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct GithubIdentity {
	#[serde(with = "empty_as_none")]
	pub(crate) api_url: Option<Url>,
	pub(crate) full_name: String,
	pub(crate) lane: String,
	pub(crate) requested: Version,
}

#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct JavaIdentity {
	pub(crate) distribution: JavaDistribution,
	pub(crate) requested: Version,
}

#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct NodeIdentity {
	pub(crate) requested: Version,
}

#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct NpmIdentity {
	#[serde(with = "empty_as_none")]
	pub(crate) git: Option<Url>,
	#[serde(with = "empty_as_none")]
	pub(crate) registry: Option<Url>,
	pub(crate) name: String,
	pub(crate) allow_scripts: bool,
	#[serde(deserialize_with = "deserialize_native")]
	pub(crate) requested: Version,
}

#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct PythonIdentity {
	pub(crate) variant: PythonVariant,
	pub(crate) x86_64_level: PythonX86_64Level,
	pub(crate) requested: Version,
}

#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct PypiIdentity {
	#[serde(with = "empty_as_none")]
	pub(crate) git: Option<Url>,
	#[serde(with = "empty_as_none")]
	pub(crate) index: Option<Url>,
	pub(crate) name: String,
	pub(crate) extras: Vec<String>,
	#[serde(deserialize_with = "deserialize_native")]
	pub(crate) requested: Version,
}

// the profile, components and targets change what gets installed so they are part of the identity
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct RustIdentity {
	pub(crate) profile: RustProfile,
	pub(crate) components: Vec<String>,
	pub(crate) targets: Vec<String>,
	pub(crate) requested: Version,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ToolKey {
	Aqua { name: String },
	Github { full_name: String },
	Java,
	Node,
	Npm { name: String },
	Python { variant: PythonVariant },
	Pypi { name: String },
	Rust,
}

impl ToolKey {
	pub(crate) fn parse(key: &str) -> Result<Self, ToolKeyError> {
		let Some((backend, name)) = key.split_once(':') else {
			return Err(ToolKeyError::MissingBackend);
		};
		match backend {
			"aqua" => {
				// registry names have two or more parts, as in kubernetes/kubernetes/kubectl
				if !regex!(r"^[a-zA-Z0-9_.~-]+(?:/[a-zA-Z0-9_.~-]+)+$").is_match(name) || name.split('/').any(|part| matches!(part, "." | "..")) {
					return Err(ToolKeyError::InvalidAquaName);
				}
				// registry names are matched exactly so the case is kept
				Ok(Self::Aqua { name: name.to_owned() })
			}
			"github" => {
				if regex!(r"^(?:\.{1,2})?$|[^a-zA-Z0-9_./-]").is_match(name) {
					return Err(ToolKeyError::InvalidGithubName);
				}
				Ok(Self::Github {
					full_name: name.to_ascii_lowercase(),
				})
			}
			"core" => match name {
				"java" => Ok(Self::Java),
				"node" => Ok(Self::Node),
				"python" => Ok(Self::Python {
					variant: PythonVariant::Default,
				}),
				// each variant is its own key so both builds can be requested together
				name if let Some(variant) = name.strip_prefix("python+") => Ok(Self::Python {
					variant: variant.parse().map_err(|()| ToolKeyError::InvalidVariant)?,
				}),
				"rust" => Ok(Self::Rust),
				_ => Err(ToolKeyError::UnsupportedCoreTool(name.to_owned())),
			},
			"npm" => {
				if !regex!(r"^(?:@[a-zA-Z0-9-_][a-zA-Z0-9-._]*/[a-zA-Z0-9-_]|[a-zA-Z0-9])[a-zA-Z0-9-._]*$").is_match(name) {
					return Err(ToolKeyError::InvalidNpmName);
				}
				// old npm names can hold uppercase letters so the case is kept
				Ok(Self::Npm { name: name.to_owned() })
			}
			"pypi" => {
				if !pypi::is_valid_name(name) {
					return Err(ToolKeyError::InvalidPypiName);
				}
				Ok(Self::Pypi {
					name: pypi::normalize_name(name),
				})
			}
			_ => Err(ToolKeyError::UnsupportedBackend(backend.to_owned())),
		}
	}
}

// aqua uses a tag as written, so a version is latest or an exact tag
pub(crate) fn parse_aqua_version(input: &str) -> Result<Version, ParseVersionError> {
	match parse_plain_version(input)? {
		Version::Prefix(_) => Err(ParseVersionError::PrefixVersion),
		version => Ok(version),
	}
}

// a lane alone is a version while nothing at all is empty
pub(crate) fn parse_github_version(input: &str) -> Result<(&str, Option<Version>), ParseVersionError> {
	let (lane, version) = Version::parse_with_lane(input);
	if lane.is_empty() && version.is_none() {
		return Err(ParseVersionError::EmptyVersion);
	}
	Ok((lane, version))
}

// the lane names the distribution as in temurin-21
pub(crate) fn parse_java_version(input: &str) -> Result<(JavaDistribution, Option<Version>), ParseVersionError> {
	let (lane, version) = Version::parse_with_lane(input);
	let distribution = JavaDistribution::from_lane(lane).ok_or(ParseVersionError::InvalidDistribution)?;
	Ok((distribution, version))
}

pub(crate) fn parse_plain_version(input: &str) -> Result<Version, ParseVersionError> {
	match Version::parse(input) {
		Version::Exact(value) if value.is_empty() => Err(ParseVersionError::EmptyVersion),
		version => Ok(version),
	}
}

pub(crate) fn parse_native_version(input: &str) -> Result<Version, ParseVersionError> {
	match Version::parse_native(input) {
		Version::Exact(value) | Version::Native(value) if value.is_empty() => Err(ParseVersionError::EmptyVersion),
		version => Ok(version),
	}
}

#[derive(Debug, PartialEq)]
pub(crate) enum ToolKeyError {
	MissingBackend,
	UnsupportedBackend(String),
	UnsupportedCoreTool(String),
	InvalidAquaName,
	InvalidGithubName,
	InvalidNpmName,
	InvalidPypiName,
	InvalidVariant,
}

impl fmt::Display for ToolKeyError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::MissingBackend => write!(f, "missing backend, expected '<backend>:<tool>'"),
			Self::UnsupportedBackend(backend) => write!(f, "unsupported backend '{backend}'"),
			Self::UnsupportedCoreTool(name) => write!(f, "unsupported core tool '{name}'"),
			Self::InvalidAquaName => write!(f, "invalid aqua package name"),
			Self::InvalidGithubName => write!(f, "invalid github repository name"),
			Self::InvalidNpmName => write!(f, "invalid npm package name"),
			Self::InvalidPypiName => write!(f, "invalid pypi package name"),
			Self::InvalidVariant => write!(f, "unknown python variant"),
		}
	}
}

impl std::error::Error for ToolKeyError {}

#[derive(Debug, PartialEq)]
pub(crate) enum ParseVersionError {
	EmptyVersion,
	PrefixVersion,
	InvalidDistribution,
}

impl fmt::Display for ParseVersionError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::EmptyVersion => write!(f, "empty version"),
			Self::PrefixVersion => write!(f, "prefix versions are not supported, expected latest or an exact tag such as =1.2.3 or v1.2.3"),
			Self::InvalidDistribution => write!(f, "missing or unknown java distribution"),
		}
	}
}

impl std::error::Error for ParseVersionError {}

#[derive(Debug, PartialEq)]
pub(crate) enum ToolSpecError {
	Key { spec: String, error: ToolKeyError },
	Version { spec: String, error: ParseVersionError },
}

impl fmt::Display for ToolSpecError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Key { spec, error } => write!(f, "invalid tool spec '{spec}':\n{error}"),
			Self::Version { spec, error } => write!(f, "invalid tool spec '{spec}':\n{error}"),
		}
	}
}

impl std::error::Error for ToolSpecError {}

#[cfg(test)]
mod tests {
	use super::*;

	pub(super) fn _key_error(spec: &str, error: ToolKeyError) -> ToolSpecError {
		ToolSpecError::Key { spec: spec.to_owned(), error }
	}

	pub(super) fn _version_error(spec: &str, error: ParseVersionError) -> ToolSpecError {
		ToolSpecError::Version { spec: spec.to_owned(), error }
	}

	#[test]
	fn rejects_invalid_specs() {
		let specs = vec![
			"owner/repo@1",
			"gitlab:owner/repo@1",
			"core:ruby@1",
			"npm:@scope@1",
			"pypi:tool[extra]@1",
			"github:owner/repo@",
			"core:node@=",
		];
		let errors = vec![
			_key_error("owner/repo@1", ToolKeyError::MissingBackend),
			_key_error("gitlab:owner/repo@1", ToolKeyError::UnsupportedBackend("gitlab".to_owned())),
			_key_error("core:ruby@1", ToolKeyError::UnsupportedCoreTool("ruby".to_owned())),
			_key_error("npm:@scope@1", ToolKeyError::InvalidNpmName),
			_key_error("pypi:tool[extra]@1", ToolKeyError::InvalidPypiName),
			_version_error("github:owner/repo@", ParseVersionError::EmptyVersion),
			_version_error("core:node@=", ParseVersionError::EmptyVersion),
		];
		for (spec, error) in specs.into_iter().zip(errors) {
			assert_eq!(ToolSpec::parse(spec), Err(error), "{spec}");
		}
	}
}

#[cfg(test)]
mod aqua_tests {
	use super::tests::{_key_error, _version_error};
	use super::*;

	fn _spec(name: &str, version: Option<Version>) -> ToolSpec {
		ToolSpec::Aqua(AquaSpec {
			name: name.to_owned(),
			version,
		})
	}

	#[test]
	fn parses_aqua_specs() {
		let exact = |value: &str| Some(Version::Exact(value.to_owned()));
		for (spec, name, version) in [
			("aqua:BurntSushi/ripgrep", "BurntSushi/ripgrep", None),
			("aqua:kubernetes/kubernetes/kubectl", "kubernetes/kubernetes/kubectl", None),
			("aqua:sr.ht/~charles/rq", "sr.ht/~charles/rq", None),
			("aqua:cli/cli@latest", "cli/cli", Some(Version::Latest)),
			("aqua:cli/cli@v2.108.0", "cli/cli", exact("v2.108.0")),
			("aqua:BurntSushi/ripgrep@=15.1.0", "BurntSushi/ripgrep", exact("15.1.0")),
		] {
			assert_eq!(ToolSpec::parse(spec).unwrap(), _spec(name, version), "{spec}");
		}
	}

	#[test]
	fn rejects_invalid_aqua_specs() {
		for spec in [
			"aqua:ripgrep",
			"aqua:owner/",
			"aqua:/repo",
			"aqua:owner/../repo",
			"aqua:owner repo/x",
			"aqua:_go/x.org/y#cmd/z",
		] {
			assert_eq!(ToolSpec::parse(spec), Err(_key_error(spec, ToolKeyError::InvalidAquaName)), "{spec}");
		}
		for spec in ["aqua:cli/cli@2", "aqua:cli/cli@2.108.0"] {
			assert_eq!(ToolSpec::parse(spec), Err(_version_error(spec, ParseVersionError::PrefixVersion)), "{spec}");
		}
	}
}

#[cfg(test)]
mod github_tests {
	use super::tests::_key_error;
	use super::*;

	fn _spec(lane: &str, version: Option<Version>) -> ToolSpec {
		ToolSpec::Github(GithubSpec {
			full_name: "owner/repo".to_owned(),
			lane: lane.to_owned(),
			version,
		})
	}

	fn _identity(lane: &str, requested: Version) -> Identity {
		Identity::Github(GithubIdentity {
			api_url: None,
			full_name: "owner/repo".to_owned(),
			lane: lane.to_owned(),
			requested,
		})
	}

	#[test]
	fn parses_github_specs() {
		let latest = Some(Version::Latest);
		let prefix = Some(Version::parse("1.2.3"));
		let exact = Some(Version::Exact("1.2.3".to_owned()));
		assert_eq!(ToolSpec::parse("github:owner/repo").unwrap(), _spec("", None));
		assert_eq!(ToolSpec::parse("github:owner/repo@cli/").unwrap(), _spec("cli/", None));
		assert_eq!(ToolSpec::parse("github:owner/repo@latest").unwrap(), _spec("", latest.clone()));
		assert_eq!(ToolSpec::parse("github:owner/repo@cli/latest").unwrap(), _spec("cli/", latest));
		assert_eq!(ToolSpec::parse("github:owner/repo@cli/1.2.3").unwrap(), _spec("cli/", prefix));
		assert_eq!(ToolSpec::parse("github:owner/repo@=cli/1.2.3").unwrap(), _spec("cli/", exact.clone()));
		assert_eq!(ToolSpec::parse("github:owner/repo@=cli@1.2.3").unwrap(), _spec("cli@", exact));
	}

	#[test]
	fn matches_github_requests() {
		let exact = Version::Exact("1.0.0".to_owned());
		let latest_req = _identity("", Version::Latest);
		let exact_req = _identity("", exact.clone());
		let lane_req = _identity("cli/", exact);
		// latest matches only the latest request
		let latest = ToolSpec::parse("github:owner/repo@latest").unwrap();
		assert!(latest.matches_loosely(&latest_req));
		assert!(!latest.matches_loosely(&exact_req));
		// any version matches both requests
		let any = ToolSpec::parse("github:owner/repo").unwrap();
		assert!(any.matches_loosely(&latest_req));
		assert!(any.matches_loosely(&exact_req));
		// lane and exact version matches only the lane request
		let lane = ToolSpec::parse("github:owner/repo@=cli/1.0.0").unwrap();
		assert!(lane.matches_loosely(&lane_req));
		assert!(!lane.matches_loosely(&exact_req));
		// lane without a version matches any version in that lane
		let any_lane_version = ToolSpec::parse("github:owner/repo@cli/").unwrap();
		assert!(any_lane_version.matches_loosely(&lane_req));
		assert!(any_lane_version.matches_loosely(&_identity("cli/", Version::Latest)));
		assert!(!any_lane_version.matches_loosely(&exact_req));
		assert!(!any_lane_version.matches_loosely(&_identity("other/", Version::Latest)));
	}

	#[test]
	fn rejects_invalid_full_name() {
		for spec in ["github:@1", "github:.@1", "github:..@1", "github:owner repo@1", "github:owner\\repo@1"] {
			assert_eq!(ToolSpec::parse(spec), Err(_key_error(spec, ToolKeyError::InvalidGithubName)), "{spec}");
		}
	}
}

#[cfg(test)]
mod java_tests {
	use super::tests::_version_error;
	use super::*;

	fn _spec(distribution: Option<JavaDistribution>, version: Option<Version>) -> ToolSpec {
		ToolSpec::Java(JavaSpec { distribution, version })
	}

	fn _identity(requested: Version) -> Identity {
		Identity::Java(JavaIdentity {
			distribution: JavaDistribution::Temurin,
			requested,
		})
	}

	#[test]
	fn parses_java_specs() {
		let temurin = Some(JavaDistribution::Temurin);
		assert_eq!(ToolSpec::parse("core:java").unwrap(), _spec(None, None));
		assert_eq!(ToolSpec::parse("core:java@temurin-").unwrap(), _spec(temurin, None));
		assert_eq!(ToolSpec::parse("core:java@temurin-21").unwrap(), _spec(temurin, Some(Version::parse("21"))));
		assert_eq!(
			ToolSpec::parse("core:java@=temurin-21.0.13.1+2").unwrap(),
			_spec(temurin, Some(Version::Exact("21.0.13.1+2".to_owned())))
		);
	}

	#[test]
	fn matches_java_distributions() {
		let prefix_req = _identity(Version::parse("21"));
		let latest_req = _identity(Version::Latest);
		// a spec without a distribution or version matches any java request
		let any = ToolSpec::parse("core:java").unwrap();
		assert!(any.matches_loosely(&prefix_req));
		assert!(any.matches_loosely(&latest_req));
		// a distribution without a version matches any version of it
		let any_version = ToolSpec::parse("core:java@temurin-").unwrap();
		assert!(any_version.matches_loosely(&prefix_req));
		assert!(any_version.matches_loosely(&latest_req));
		let prefix = ToolSpec::parse("core:java@temurin-21").unwrap();
		assert!(prefix.matches_loosely(&prefix_req));
		assert!(!prefix.matches_loosely(&latest_req));
	}

	#[test]
	fn rejects_invalid_distribution() {
		for spec in ["core:java@21", "core:java@temurin", "core:java@openjdk-21"] {
			assert_eq!(ToolSpec::parse(spec), Err(_version_error(spec, ParseVersionError::InvalidDistribution)), "{spec}");
		}
	}
}

#[cfg(test)]
mod npm_tests {
	use super::*;

	fn _spec(name: &str, version: Option<&str>) -> ToolSpec {
		ToolSpec::Npm(NpmSpec {
			name: name.to_owned(),
			version: version.map(Version::parse_native),
		})
	}

	#[test]
	fn parses_npm_specs() {
		assert_eq!(ToolSpec::parse("npm:tool@1").unwrap(), _spec("tool", Some("1")));
		assert_eq!(ToolSpec::parse("npm:tool@latest-10").unwrap(), _spec("tool", Some("latest-10")));
		assert_eq!(ToolSpec::parse("npm:@scope/tool").unwrap(), _spec("@scope/tool", None));
		assert_eq!(ToolSpec::parse("npm:@scope/tool@1").unwrap(), _spec("@scope/tool", Some("1")));
	}
}

#[cfg(test)]
mod python_tests {
	use super::tests::_key_error;
	use super::*;

	fn _spec(variant: PythonVariant, version: Option<Version>) -> ToolSpec {
		ToolSpec::Python(PythonSpec { variant, version })
	}

	fn _identity(variant: PythonVariant) -> Identity {
		Identity::Python(PythonIdentity {
			variant,
			x86_64_level: PythonX86_64Level::V1,
			requested: Version::parse("3.14"),
		})
	}

	#[test]
	fn parses_python_specs() {
		let version = Some(Version::parse("3.14"));
		assert_eq!(ToolSpec::parse("core:python").unwrap(), _spec(PythonVariant::Default, None));
		assert_eq!(ToolSpec::parse("core:python@3.14").unwrap(), _spec(PythonVariant::Default, version.clone()));
		assert_eq!(
			ToolSpec::parse("core:python+freethreaded@3.14").unwrap(),
			_spec(PythonVariant::Freethreaded, version)
		);
		assert_eq!(
			ToolSpec::parse("core:python+freethreaded+debug").unwrap(),
			_spec(PythonVariant::FreethreadedDebug, None)
		);
	}

	#[test]
	fn matches_python_variants() {
		let default_req = _identity(PythonVariant::Default);
		let freethreaded_req = _identity(PythonVariant::Freethreaded);
		// a spec without a variant matches only the default build
		let default = ToolSpec::parse("core:python@3.14").unwrap();
		assert!(default.matches_loosely(&default_req));
		assert!(!default.matches_loosely(&freethreaded_req));
		let freethreaded = ToolSpec::parse("core:python+freethreaded").unwrap();
		assert!(freethreaded.matches_loosely(&freethreaded_req));
		assert!(!freethreaded.matches_loosely(&default_req));
	}

	#[test]
	fn rejects_invalid_variant() {
		let specs = vec!["core:python+", "core:python+freethread@3.14", "core:node+freethreaded"];
		let errors = vec![
			_key_error("core:python+", ToolKeyError::InvalidVariant),
			_key_error("core:python+freethread@3.14", ToolKeyError::InvalidVariant),
			_key_error("core:node+freethreaded", ToolKeyError::UnsupportedCoreTool("node+freethreaded".to_owned())),
		];
		for (spec, error) in specs.into_iter().zip(errors) {
			assert_eq!(ToolSpec::parse(spec), Err(error), "{spec}");
		}
	}
}

#[cfg(test)]
mod pypi_tests {
	use super::*;

	#[test]
	fn parses_pypi_specs() {
		for spec in ["pypi:my-tool@=1.0", "pypi:My_.Tool@=1.0"] {
			let expected = ToolSpec::Pypi(PypiSpec {
				name: "my-tool".to_owned(),
				version: Some(Version::Exact("1.0".to_owned())),
			});
			assert_eq!(ToolSpec::parse(spec).unwrap(), expected, "{spec}");
		}
	}
}
