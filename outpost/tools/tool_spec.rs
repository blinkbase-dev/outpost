use std::fmt;

use regex::regex;

use super::tool_request::RequestedTool;
use super::version::Version;
use crate::backend::java::JavaDistribution;
use crate::backend::python::PythonVariant;

#[derive(Debug, PartialEq)]
pub(crate) enum ToolSpec {
	Github(GithubSpec),
	Java(JavaSpec),
	Node(NodeSpec),
	Python(PythonSpec),
}

impl ToolSpec {
	pub(crate) fn parse(spec: &str) -> Result<Self, ToolSpecError> {
		let (key, version) = match spec.split_once('@') {
			Some((key, version)) => (key, Some(version)),
			None => (spec, None),
		};
		Ok(match ToolKey::parse(key).map_err(|error| ToolSpecError::Key { spec: spec.to_owned(), error })? {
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
			ToolKey::Python { variant } => {
				let version = version
					.map(parse_plain_version)
					.transpose()
					.map_err(|error| ToolSpecError::Version { spec: spec.to_owned(), error })?;
				Self::Python(PythonSpec { variant, version })
			}
		})
	}

	pub(crate) fn matches(&self, request: &RequestedTool) -> bool {
		match (self, request) {
			(Self::Github(spec), RequestedTool::Github(req)) => {
				spec.full_name == req.full_name
					&& (spec.lane == req.lane || (spec.lane.is_empty() && spec.version.is_none()))
					&& spec.version.as_ref().is_none_or(|version| version == &req.version)
			}
			(Self::Java(spec), RequestedTool::Java(req)) => {
				spec.distribution.is_none_or(|distribution| distribution == req.distribution) && spec.version.as_ref().is_none_or(|version| version == &req.version)
			}
			(Self::Node(spec), RequestedTool::Node(req)) => spec.version.as_ref().is_none_or(|version| version == &req.version),
			(Self::Python(spec), RequestedTool::Python(req)) => spec.variant == req.variant && spec.version.as_ref().is_none_or(|version| version == &req.version),
			_ => false,
		}
	}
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
pub(crate) struct PythonSpec {
	variant: PythonVariant,
	version: Option<Version>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ToolKey {
	Github { full_name: String },
	Java,
	Node,
	Python { variant: PythonVariant },
}

impl ToolKey {
	pub(crate) fn parse(key: &str) -> Result<Self, ToolKeyError> {
		let Some((backend, name)) = key.split_once(':') else {
			return Err(ToolKeyError::MissingBackend);
		};
		match backend {
			"github" => {
				if regex!(r"^(?:\.{1,2})?$|[^a-zA-Z0-9_./-]").is_match(name) {
					return Err(ToolKeyError::InvalidFullName);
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
				_ => Err(ToolKeyError::UnsupportedCoreTool(name.to_owned())),
			},
			_ => Err(ToolKeyError::UnsupportedBackend(backend.to_owned())),
		}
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

// a lane on a tool without lanes is a mistake, not part of an exact version
pub(crate) fn parse_plain_version(input: &str) -> Result<Version, ParseVersionError> {
	match Version::parse_with_lane(input) {
		(lane, _) if !lane.is_empty() => Err(ParseVersionError::UnexpectedLane),
		(_, Some(version)) => Ok(version),
		(_, None) => Err(ParseVersionError::EmptyVersion),
	}
}

#[derive(Debug, PartialEq)]
pub(crate) enum ToolKeyError {
	MissingBackend,
	UnsupportedBackend(String),
	UnsupportedCoreTool(String),
	InvalidFullName,
	InvalidVariant,
}

impl fmt::Display for ToolKeyError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::MissingBackend => write!(f, "missing backend, expected '<backend>:<tool>'"),
			Self::UnsupportedBackend(backend) => write!(f, "unsupported backend '{backend}'"),
			Self::UnsupportedCoreTool(name) => write!(f, "unsupported core tool '{name}'"),
			Self::InvalidFullName => write!(f, "invalid full name"),
			Self::InvalidVariant => write!(f, "unknown python variant"),
		}
	}
}

impl std::error::Error for ToolKeyError {}

#[derive(Debug, PartialEq)]
pub(crate) enum ParseVersionError {
	EmptyVersion,
	InvalidDistribution,
	UnexpectedLane,
}

impl fmt::Display for ParseVersionError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::EmptyVersion => write!(f, "empty version"),
			Self::InvalidDistribution => write!(f, "missing or unknown java distribution"),
			Self::UnexpectedLane => write!(f, "this tool does not take a lane"),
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
			Self::Key { spec, error } => write!(f, "invalid tool spec '{spec}': {error}"),
			Self::Version { spec, error } => write!(f, "invalid tool spec '{spec}': {error}"),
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
			"github:owner/repo@",
			"core:node@=",
			"core:node@lts-20",
		];
		let errors = vec![
			_key_error("owner/repo@1", ToolKeyError::MissingBackend),
			_key_error("gitlab:owner/repo@1", ToolKeyError::UnsupportedBackend("gitlab".to_owned())),
			_key_error("core:ruby@1", ToolKeyError::UnsupportedCoreTool("ruby".to_owned())),
			_version_error("github:owner/repo@", ParseVersionError::EmptyVersion),
			_version_error("core:node@=", ParseVersionError::EmptyVersion),
			_version_error("core:node@lts-20", ParseVersionError::UnexpectedLane),
		];
		for (spec, error) in specs.into_iter().zip(errors) {
			assert_eq!(ToolSpec::parse(spec), Err(error), "{spec}");
		}
	}
}

#[cfg(test)]
mod github_tests {
	use std::path::PathBuf;

	use super::tests::_key_error;
	use super::*;
	use crate::tools::tool_request::GithubRequest;

	fn _spec(lane: &str, version: Option<Version>) -> ToolSpec {
		ToolSpec::Github(GithubSpec {
			full_name: "owner/repo".to_owned(),
			lane: lane.to_owned(),
			version,
		})
	}

	fn _request(lane: &str, version: Version) -> RequestedTool {
		RequestedTool::Github(GithubRequest {
			api_url: String::new(),
			full_name: "owner/repo".to_owned(),
			lane: lane.to_owned(),
			version,
			search_paths: vec![PathBuf::new()],
			exposed: None,
			rename_shims: None,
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
		let latest_req = _request("", Version::Latest);
		let exact_req = _request("", exact.clone());
		let lane_req = _request("cli/", exact);
		// latest matches only the latest request
		let latest = ToolSpec::parse("github:owner/repo@latest").unwrap();
		assert!(latest.matches(&latest_req));
		assert!(!latest.matches(&exact_req));
		// any version matches both requests
		let any = ToolSpec::parse("github:owner/repo").unwrap();
		assert!(any.matches(&latest_req));
		assert!(any.matches(&exact_req));
		// lane and exact version matches only the lane request
		let lane = ToolSpec::parse("github:owner/repo@=cli/1.0.0").unwrap();
		assert!(lane.matches(&lane_req));
		assert!(!lane.matches(&exact_req));
		// lane without a version matches any version in that lane
		let any_lane_version = ToolSpec::parse("github:owner/repo@cli/").unwrap();
		assert!(any_lane_version.matches(&lane_req));
		assert!(any_lane_version.matches(&_request("cli/", Version::Latest)));
		assert!(!any_lane_version.matches(&exact_req));
		assert!(!any_lane_version.matches(&_request("other/", Version::Latest)));
	}

	#[test]
	fn rejects_invalid_full_name() {
		for spec in ["github:@1", "github:.@1", "github:..@1", "github:owner repo@1", "github:owner\\repo@1"] {
			assert_eq!(ToolSpec::parse(spec), Err(_key_error(spec, ToolKeyError::InvalidFullName)), "{spec}");
		}
	}
}

#[cfg(test)]
mod java_tests {
	use super::tests::_version_error;
	use super::*;
	use crate::backend::java;
	use crate::tools::tool_request::JavaRequest;

	fn _spec(distribution: Option<JavaDistribution>, version: Option<Version>) -> ToolSpec {
		ToolSpec::Java(JavaSpec { distribution, version })
	}

	fn _request(version: Version) -> RequestedTool {
		RequestedTool::Java(JavaRequest {
			distribution: JavaDistribution::Temurin,
			version,
			search_paths: java::search_paths(),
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
		let prefix_req = _request(Version::parse("21"));
		let latest_req = _request(Version::Latest);
		// a spec without a distribution or version matches any java request
		let any = ToolSpec::parse("core:java").unwrap();
		assert!(any.matches(&prefix_req));
		assert!(any.matches(&latest_req));
		// a distribution without a version matches any version of it
		let any_version = ToolSpec::parse("core:java@temurin-").unwrap();
		assert!(any_version.matches(&prefix_req));
		assert!(any_version.matches(&latest_req));
		let prefix = ToolSpec::parse("core:java@temurin-21").unwrap();
		assert!(prefix.matches(&prefix_req));
		assert!(!prefix.matches(&latest_req));
	}

	#[test]
	fn rejects_invalid_distribution() {
		for spec in ["core:java@21", "core:java@temurin", "core:java@openjdk-21"] {
			assert_eq!(ToolSpec::parse(spec), Err(_version_error(spec, ParseVersionError::InvalidDistribution)), "{spec}");
		}
	}
}

#[cfg(test)]
mod python_tests {
	use super::tests::_key_error;
	use super::*;
	use crate::backend::python::{self, PythonX86_64Level};
	use crate::tools::tool_request::PythonRequest;

	fn _spec(variant: PythonVariant, version: Option<Version>) -> ToolSpec {
		ToolSpec::Python(PythonSpec { variant, version })
	}

	fn _request(variant: PythonVariant) -> RequestedTool {
		RequestedTool::Python(PythonRequest {
			variant,
			version: Version::parse("3.14"),
			x86_64_level: PythonX86_64Level::V1,
			search_paths: python::search_paths(variant),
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
		let default_req = _request(PythonVariant::Default);
		let freethreaded_req = _request(PythonVariant::Freethreaded);
		// a spec without a variant matches only the default build
		let default = ToolSpec::parse("core:python@3.14").unwrap();
		assert!(default.matches(&default_req));
		assert!(!default.matches(&freethreaded_req));
		let freethreaded = ToolSpec::parse("core:python+freethreaded").unwrap();
		assert!(freethreaded.matches(&freethreaded_req));
		assert!(!freethreaded.matches(&default_req));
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
