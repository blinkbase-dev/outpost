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
		let (backend, rest) = spec.split_once(':').ok_or_else(|| ToolSpecError::MissingBackend(spec.to_owned()))?;
		match backend {
			"github" => {
				let (full_name, version) = match rest.split_once('@') {
					Some((full_name, version)) => (full_name, Some(version)),
					None => (rest, None),
				};
				if regex!(r"^(?:\.{1,2})?$|[^a-zA-Z0-9_./-]").is_match(full_name) {
					return Err(ToolSpecError::InvalidFullName(full_name.to_owned()));
				}
				let (lane, version) = match version {
					Some(version) => {
						let (lane, version) = Version::parse_with_lane(version);
						if lane.is_empty() && version.is_none() {
							return Err(ToolSpecError::EmptyVersion(spec.to_owned()));
						}
						(lane.to_owned(), version)
					}
					None => (String::new(), None),
				};
				Ok(Self::Github(GithubSpec {
					full_name: full_name.to_ascii_lowercase(),
					lane,
					version,
				}))
			}
			"core" => {
				let (name, version) = match rest.split_once('@') {
					Some((name, version)) => (name, Some(version)),
					None => (rest, None),
				};
				let version = version.map(Version::parse_with_lane);
				match name {
					// the lane names the distribution as in temurin-21
					"java" => {
						let (distribution, version) = match version {
							Some((lane, version)) => {
								let distribution = JavaDistribution::from_lane(lane).ok_or_else(|| ToolSpecError::InvalidDistribution(spec.to_owned()))?;
								(Some(distribution), version)
							}
							None => (None, None),
						};
						Ok(Self::Java(JavaSpec { distribution, version }))
					}
					"node" => Ok(Self::Node(NodeSpec {
						version: _version_without_lane(spec, version)?,
					})),
					name if name == "python" || name.starts_with("python+") => {
						// a spec without a variant means the default build
						let variant = match name.split_once('+') {
							Some((_, variant)) => variant.parse().map_err(|()| ToolSpecError::InvalidVariant(spec.to_owned()))?,
							None => PythonVariant::Default,
						};
						Ok(Self::Python(PythonSpec {
							version: _version_without_lane(spec, version)?,
							variant,
						}))
					}
					_ => Err(ToolSpecError::InvalidFullName(name.to_owned())),
				}
			}
			_ => Err(ToolSpecError::UnsupportedBackend(backend.to_owned())),
		}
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

// a lane on a tool without lanes is a mistake, not part of an exact version
fn _version_without_lane(spec: &str, version: Option<(&str, Option<Version>)>) -> Result<Option<Version>, ToolSpecError> {
	match version {
		Some((lane, _)) if !lane.is_empty() => Err(ToolSpecError::UnexpectedLane(spec.to_owned())),
		Some((_, None)) => Err(ToolSpecError::EmptyVersion(spec.to_owned())),
		Some((_, version)) => Ok(version),
		None => Ok(None),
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
	version: Option<Version>,
	variant: PythonVariant,
}

#[derive(Debug, PartialEq)]
pub(crate) enum ToolSpecError {
	MissingBackend(String),
	UnsupportedBackend(String),
	InvalidFullName(String),
	UnexpectedLane(String),
	EmptyVersion(String),
	InvalidDistribution(String),
	InvalidVariant(String),
}

impl fmt::Display for ToolSpecError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::MissingBackend(spec) => write!(f, "invalid tool spec '{spec}': expected '<backend>:<tool>[@<version>]'"),
			Self::UnsupportedBackend(backend) => write!(f, "unsupported backend '{backend}'"),
			Self::InvalidFullName(name) => write!(f, "invalid tool name '{name}'"),
			Self::UnexpectedLane(spec) => write!(f, "invalid tool spec '{spec}': this tool does not take a lane"),
			Self::EmptyVersion(spec) => write!(f, "invalid tool spec '{spec}': empty version"),
			Self::InvalidDistribution(spec) => write!(f, "invalid tool spec '{spec}': missing or unknown java distribution"),
			Self::InvalidVariant(spec) => write!(f, "invalid tool spec '{spec}': unknown python variant"),
		}
	}
}

impl std::error::Error for ToolSpecError {}

#[cfg(test)]
mod tests {
	use std::path::PathBuf;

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
	fn parses_specs() {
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
	fn matches_requests() {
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
	fn rejects_invalid_specs() {
		let specs = vec![
			"owner/repo@1",
			"gitlab:owner/repo@1",
			"github:owner/repo@",
			"github:@1",
			"github:.@1",
			"github:owner repo@1",
			"core:node@lts-20",
			"core:node@=",
		];
		let errors = vec![
			ToolSpecError::MissingBackend("owner/repo@1".to_owned()),
			ToolSpecError::UnsupportedBackend("gitlab".to_owned()),
			ToolSpecError::EmptyVersion("github:owner/repo@".to_owned()),
			ToolSpecError::InvalidFullName(String::new()),
			ToolSpecError::InvalidFullName(".".to_owned()),
			ToolSpecError::InvalidFullName("owner repo".to_owned()),
			ToolSpecError::UnexpectedLane("core:node@lts-20".to_owned()),
			ToolSpecError::EmptyVersion("core:node@=".to_owned()),
		];
		for (spec, error) in specs.into_iter().zip(errors) {
			assert_eq!(ToolSpec::parse(spec), Err(error), "{spec}");
		}
	}
}

#[cfg(test)]
mod java_tests {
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
		for spec in ["core:java@21", "core:java@openjdk-21"] {
			assert_eq!(ToolSpec::parse(spec), Err(ToolSpecError::InvalidDistribution(spec.to_owned())), "{spec}");
		}
	}
}

#[cfg(test)]
mod python_tests {
	use super::*;
	use crate::backend::python;
	use crate::tools::tool_request::PythonRequest;

	fn _spec(version: Option<Version>, variant: PythonVariant) -> ToolSpec {
		ToolSpec::Python(PythonSpec { version, variant })
	}

	fn _request(variant: PythonVariant) -> RequestedTool {
		RequestedTool::Python(PythonRequest {
			version: Version::parse("3.14"),
			variant,
			search_paths: python::search_paths(variant),
		})
	}

	#[test]
	fn parses_python_specs() {
		let version = Some(Version::parse("3.14"));
		assert_eq!(ToolSpec::parse("core:python").unwrap(), _spec(None, PythonVariant::Default));
		assert_eq!(ToolSpec::parse("core:python@3.14").unwrap(), _spec(version.clone(), PythonVariant::Default));
		assert_eq!(
			ToolSpec::parse("core:python+freethreaded@3.14").unwrap(),
			_spec(version, PythonVariant::Freethreaded)
		);
		assert_eq!(
			ToolSpec::parse("core:python+freethreaded+debug").unwrap(),
			_spec(None, PythonVariant::FreethreadedDebug)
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
			ToolSpecError::InvalidVariant("core:python+".to_owned()),
			ToolSpecError::InvalidVariant("core:python+freethread@3.14".to_owned()),
			ToolSpecError::InvalidFullName("node+freethreaded".to_owned()),
		];
		for (spec, error) in specs.into_iter().zip(errors) {
			assert_eq!(ToolSpec::parse(spec), Err(error), "{spec}");
		}
	}
}
