use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::{Component, Path, PathBuf};

use super::archive::ToolResolution;
use super::lock::{Identity, LockedTool};
use super::tool_spec::{ParseVersionError, ToolKey, parse_github_version, parse_java_version, parse_plain_version};
use super::version::Version;
use crate::backend::java::JavaDistribution;
use crate::backend::python::{PythonVariant, PythonX86_64Level};
use crate::backend::{github, java, node, python};
use crate::config::loader::{ConfigFile, ConfigScope, ToolOptions, ToolTable};

pub(crate) fn requests(files: &[ConfigFile]) -> Result<Vec<ToolRequest>, ToolRequestError> {
	let mut requests = Vec::new();
	for file in files {
		for (key, tool) in &file.config.tools {
			requests.push(ToolRequest {
				origin: file.path.clone(),
				scope: file.scope,
				lock_path: file.lock_path.clone(),
				tool: RequestedTool::parse(&file.path, key, tool)?,
			});
		}
	}
	Ok(requests)
}

#[derive(Debug, PartialEq)]
pub(crate) struct ToolRequest {
	pub(crate) origin: PathBuf,
	pub(crate) scope: ConfigScope,
	pub(crate) lock_path: PathBuf,
	pub(crate) tool: RequestedTool,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum RequestedTool {
	Github(GithubRequest),
	Java(JavaRequest),
	Node(NodeRequest),
	Python(PythonRequest),
}

impl RequestedTool {
	pub(crate) fn identity(&self) -> Identity {
		match self {
			Self::Github(req) => Identity::Github {
				api_url: req.api_url.clone(),
				full_name: req.full_name.clone(),
				lane: req.lane.clone(),
				version: req.version.clone(),
			},
			Self::Java(req) => Identity::Java {
				distribution: req.distribution,
				version: req.version.clone(),
			},
			Self::Node(req) => Identity::Node { version: req.version.clone() },
			Self::Python(req) => Identity::Python {
				variant: req.variant,
				x86_64_level: req.x86_64_level,
				version: req.version.clone(),
			},
		}
	}

	pub(crate) fn install_path(&self, resolution: &ToolResolution) -> PathBuf {
		let version = resolution.version();
		match (self, resolution) {
			(Self::Github(req), _) => github::install_path(&req.api_url, &req.full_name, version),
			(Self::Java(req), _) => java::install_path(req.distribution, version),
			(Self::Node(_), _) => node::install_path(version),
			(Self::Python(req), ToolResolution::Python(res)) => python::install_path(req.variant, req.x86_64_level, version, &res.build),
			(Self::Python(_), _) => unreachable!("a python request resolves to a python build"),
		}
	}

	pub(crate) fn search_paths(&self) -> &[PathBuf] {
		match self {
			Self::Github(req) => &req.search_paths,
			Self::Java(req) => &req.search_paths,
			Self::Node(req) => &req.search_paths,
			Self::Python(req) => &req.search_paths,
		}
	}

	pub(crate) fn install_prefix_matches(&self, other: &Self) -> bool {
		match (self, other) {
			(Self::Github(req), Self::Github(other)) => req.api_url == other.api_url && req.full_name == other.full_name,
			(Self::Java(_), Self::Java(_)) => true,
			(Self::Node(_), Self::Node(_)) => true,
			(Self::Python(_), Self::Python(_)) => true,
			_ => false,
		}
	}

	pub(crate) fn install_prefix_matches_locked(&self, locked: &LockedTool) -> bool {
		match (self, locked) {
			(Self::Github(req), LockedTool::Github(lock)) => req.api_url == lock.api_url && req.full_name == lock.full_name,
			(Self::Java(_), LockedTool::Java(_)) => true,
			(Self::Node(_), LockedTool::Node(_)) => true,
			(Self::Python(_), LockedTool::Python(_)) => true,
			_ => false,
		}
	}

	fn parse(path: &Path, key: &str, tool: &ToolTable) -> Result<Self, ToolRequestError> {
		let invalid_version = |error| ToolRequestError::Version {
			path: path.to_path_buf(),
			key: key.to_owned(),
			error,
		};
		match (&tool.key, &tool.options) {
			(ToolKey::Github { full_name }, ToolOptions::Github(table)) => {
				let (lane, version) = parse_github_version(&table.version).map_err(invalid_version)?;
				let version = version.ok_or_else(|| invalid_version(ParseVersionError::EmptyVersion))?;
				let search_paths = _search_paths(path, key, table.search_paths.as_deref(), || vec![PathBuf::new()])?;
				// reject blank patterns since they cannot match a binary
				for pattern in table.exposed.iter().flatten() {
					if pattern.trim().is_empty() {
						return Err(ToolRequestError::InvalidExposed {
							path: path.to_path_buf(),
							key: key.to_owned(),
						});
					}
				}
				// sources are globs matched against install-relative paths and targets are plain shim names
				for (source, target) in table.rename_shims.iter().flatten() {
					if source.trim().is_empty() || target.trim().is_empty() || !_is_plain_name(target) {
						return Err(ToolRequestError::InvalidRenameShims {
							path: path.to_path_buf(),
							key: key.to_owned(),
						});
					}
				}
				Ok(Self::Github(GithubRequest {
					api_url: table.api_url.clone(),
					full_name: full_name.clone(),
					lane: lane.to_owned(),
					version,
					search_paths,
					exposed: table.exposed.clone(),
					rename_shims: table.rename_shims.clone(),
				}))
			}
			(ToolKey::Java, ToolOptions::Java(table)) => {
				let (distribution, version) = parse_java_version(&table.version).map_err(invalid_version)?;
				let version = version.ok_or_else(|| invalid_version(ParseVersionError::EmptyVersion))?;
				Ok(Self::Java(JavaRequest {
					distribution,
					version,
					search_paths: _search_paths(path, key, table.search_paths.as_deref(), java::search_paths)?,
				}))
			}
			(ToolKey::Node, ToolOptions::Node(table)) => Ok(Self::Node(NodeRequest {
				version: parse_plain_version(&table.version).map_err(invalid_version)?,
				search_paths: _search_paths(path, key, table.search_paths.as_deref(), || vec![PathBuf::new()])?,
			})),
			(&ToolKey::Python { variant }, ToolOptions::Python(table)) => Ok(Self::Python(PythonRequest {
				variant,
				version: parse_plain_version(&table.version).map_err(invalid_version)?,
				x86_64_level: table.x86_64_level.unwrap_or_default(), // v1 is the baseline so leaving the level out asks for the same build
				search_paths: _search_paths(path, key, table.search_paths.as_deref(), || python::search_paths(variant))?,
			})),
			_ => unreachable!("the loader picks the options from the key"),
		}
	}
}

// search paths stay inside the install folder and dots are dropped so found paths stay plain
fn _search_paths(path: &Path, key: &str, search_paths: Option<&[String]>, default: impl FnOnce() -> Vec<PathBuf>) -> Result<Vec<PathBuf>, ToolRequestError> {
	// an empty list reads as unset
	let Some(search_paths) = search_paths.filter(|search_paths| !search_paths.is_empty()) else {
		return Ok(default());
	};
	let invalid = || ToolRequestError::InvalidSearchPaths {
		path: path.to_path_buf(),
		key: key.to_owned(),
	};
	let mut plain = Vec::with_capacity(search_paths.len());
	for search_path in search_paths {
		if search_path.trim().is_empty() {
			return Err(invalid());
		}
		let mut normal = PathBuf::new();
		// a leading . is dropped while .. and roots would leave the install folder
		for component in Path::new(search_path).components() {
			match component {
				Component::Normal(part) => normal.push(part),
				Component::CurDir => {}
				_ => return Err(invalid()),
			}
		}
		plain.push(normal);
	}
	Ok(plain)
}

fn _is_plain_name(name: &str) -> bool {
	let mut components = Path::new(name).components();
	matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct GithubRequest {
	pub(crate) api_url: String,
	pub(crate) full_name: String,
	pub(crate) lane: String,
	pub(crate) version: Version,
	pub(crate) search_paths: Vec<PathBuf>,
	pub(crate) exposed: Option<Vec<String>>,
	pub(crate) rename_shims: Option<BTreeMap<String, String>>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct JavaRequest {
	pub(crate) distribution: JavaDistribution,
	pub(crate) version: Version,
	pub(crate) search_paths: Vec<PathBuf>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct NodeRequest {
	pub(crate) version: Version,
	pub(crate) search_paths: Vec<PathBuf>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PythonRequest {
	pub(crate) variant: PythonVariant,
	pub(crate) version: Version,
	pub(crate) x86_64_level: PythonX86_64Level,
	pub(crate) search_paths: Vec<PathBuf>,
}

#[derive(Clone)]
pub(crate) struct ToolRequestSet {
	pub(crate) origins: Vec<PathBuf>,
	pub(crate) lock_paths: Vec<PathBuf>,
	pub(crate) tool: RequestedTool,
}

impl ToolRequestSet {
	// group requests by tool and lock so each tool is checked against its own lock
	pub(crate) fn from_requests<'a>(requests: impl IntoIterator<Item = &'a ToolRequest>) -> Vec<Self> {
		let mut index: HashMap<(&'a PathBuf, Identity), usize> = HashMap::new();
		let mut sets: Vec<Self> = Vec::new();
		for request in requests {
			let key = (&request.lock_path, request.tool.identity());
			match index.get(&key) {
				Some(&index) => sets[index].origins.push(request.origin.clone()),
				None => {
					index.insert(key, sets.len());
					sets.push(Self {
						origins: vec![request.origin.clone()],
						lock_paths: vec![request.lock_path.clone()],
						tool: request.tool.clone(),
					});
				}
			}
		}
		sets
	}

	// merge sets of the same tool across locks so each tool resolves once
	pub(crate) fn merge_by_identity(sets: Vec<Self>) -> Vec<Self> {
		let mut index: HashMap<Identity, usize> = HashMap::with_capacity(sets.len());
		let mut merged: Vec<Self> = Vec::with_capacity(sets.len());
		for set in sets {
			let identity = set.tool.identity();
			match index.get(&identity) {
				Some(&index) => {
					merged[index].origins.extend(set.origins);
					merged[index].lock_paths.extend(set.lock_paths);
				}
				None => {
					index.insert(identity, merged.len());
					merged.push(set);
				}
			}
		}
		merged
	}
}

#[derive(Debug)]
pub(crate) enum ToolRequestError {
	Version { path: PathBuf, key: String, error: ParseVersionError },
	InvalidSearchPaths { path: PathBuf, key: String },
	InvalidExposed { path: PathBuf, key: String },
	InvalidRenameShims { path: PathBuf, key: String },
}

impl fmt::Display for ToolRequestError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Version { path, key, error } => write!(f, "invalid version for '{key}' from '{}': {error}", path.display()),
			Self::InvalidSearchPaths { path, key } => write!(
				f,
				"invalid 'search_paths' for '{key}' from '{}': expected relative paths inside the install folder",
				path.display()
			),
			Self::InvalidExposed { path, key } => write!(f, "invalid 'exposed' for '{key}' from '{}': expected non-empty patterns", path.display()),
			Self::InvalidRenameShims { path, key } => write!(
				f,
				"invalid 'rename_shims' for '{key}' from '{}': expected non-empty path patterns and plain shim names",
				path.display()
			),
		}
	}
}

impl std::error::Error for ToolRequestError {}

#[cfg(test)]
mod tests {
	use indoc::{formatdoc, indoc};

	use super::*;
	use crate::config::loader::Config;

	pub(super) fn _request(full_name: &str, lane: &str, version: Version) -> ToolRequest {
		ToolRequest {
			origin: PathBuf::from("outpost.toml"),
			scope: ConfigScope::Project,
			lock_path: PathBuf::from("outpost.lock"),
			tool: RequestedTool::Github(GithubRequest {
				api_url: String::new(),
				full_name: full_name.to_owned(),
				lane: lane.to_owned(),
				version,
				search_paths: vec![PathBuf::new()],
				exposed: None,
				rename_shims: None,
			}),
		}
	}

	pub(super) fn _config(path: &str, body: &str) -> ConfigFile {
		ConfigFile {
			path: PathBuf::from(path),
			scope: ConfigScope::Project,
			lock_path: PathBuf::from("outpost.lock"),
			config: Config::parse(Path::new(path), body).unwrap(),
		}
	}

	pub(super) fn _version_error(config: ConfigFile) -> Option<ParseVersionError> {
		match requests(&[config]) {
			Err(ToolRequestError::Version { error, .. }) => Some(error),
			_ => None,
		}
	}

	#[test]
	fn parses_latest() {
		let body = indoc! {r#"
		[tools]
		"github:owner/repo" = "latest"
		"#};
		let config = _config("outpost.toml", body);
		assert_eq!(requests(&[config]).unwrap(), vec![_request("owner/repo", "", Version::Latest)]);
	}

	#[test]
	fn parses_exact() {
		let body = indoc! {r#"
		[tools]
		"github:owner/repo" = "=0.26.0"
		"#};
		let config = _config("outpost.toml", body);
		assert_eq!(requests(&[config]).unwrap(), vec![_request("owner/repo", "", Version::Exact("0.26.0".to_owned()))]);
	}

	#[test]
	fn parses_lanes() {
		let body = indoc! {r#"
		[tools]
		"github:owner/repo" = "=cli/1.2.3"
		"#};
		let config = _config("outpost.toml", body);
		assert_eq!(requests(&[config]).unwrap(), vec![_request(
			"owner/repo",
			"cli/",
			Version::Exact("1.2.3".to_owned())
		)]);
		let body = indoc! {r#"
		[tools]
		"github:owner/repo" = "tool-10"
		"#};
		let config = _config("outpost.toml", body);
		assert_eq!(requests(&[config]).unwrap(), vec![_request("owner/repo", "tool-", Version::parse("10"))]);
	}

	#[test]
	fn parses_dotted_full_name() {
		let body = indoc! {r#"
		[tools]
		"github:owner/repo.js" = "latest"
		"#};
		let config = _config("outpost.toml", body);
		assert_eq!(requests(&[config]).unwrap(), vec![_request("owner/repo.js", "", Version::Latest)]);
	}

	#[test]
	fn parses_table_form() {
		let body = indoc! {r#"
		[tools]
		"github:owner/repo" = { version = "=0.26.0" }
		"github:owner/other" = { version = "=0.26.0", api_url = "http://127.0.0.1:8080", exposed = ["tool", "bin/*"], rename_shims = { "tool_*" = "tool" } }
		"#};
		let config = _config("outpost.toml", body);
		let mut other = _request("owner/other", "", Version::Exact("0.26.0".to_owned()));
		let RequestedTool::Github(req) = &mut other.tool else {
			panic!("expected a github request");
		};
		req.api_url = "http://127.0.0.1:8080".to_owned();
		req.exposed = Some(vec!["tool".to_owned(), "bin/*".to_owned()]);
		req.rename_shims = Some(BTreeMap::from([("tool_*".to_owned(), "tool".to_owned())]));
		assert_eq!(requests(&[config]).unwrap(), vec![
			other,
			_request("owner/repo", "", Version::Exact("0.26.0".to_owned()))
		]);
	}

	#[test]
	fn keeps_requests_from_every_file() {
		let system_body = indoc! {r#"
		[tools]
		"github:owner/repo" = "1"
		"#};
		let system = _config("system/outpost.toml", system_body);
		let project_body = indoc! {r#"
		[tools]
		"github:owner/repo" = "2"
		"#};
		let project = _config("project/outpost.toml", project_body);
		let nested_body = indoc! {r#"
		[tools]
		"github:owner/repo" = "1"
		"#};
		let nested = _config("project/nested/outpost.toml", nested_body);
		assert_eq!(requests(&[system, project, nested]).unwrap(), vec![
			ToolRequest {
				origin: PathBuf::from("system/outpost.toml"),
				.._request("owner/repo", "", Version::parse("1"))
			},
			ToolRequest {
				origin: PathBuf::from("project/outpost.toml"),
				.._request("owner/repo", "", Version::parse("2"))
			},
			// the same request from another file is still a separate request
			ToolRequest {
				origin: PathBuf::from("project/nested/outpost.toml"),
				.._request("owner/repo", "", Version::parse("1"))
			},
		]);
	}

	#[test]
	fn rejects_lane_for_core_tools() {
		let tools = indoc! {r#"
		"core:node" = "lts-20"
		"core:python" = "lts-20"
		"#};
		for tool in tools.lines() {
			let config = _config("outpost.toml", &format!("[tools]\n{tool}"));
			assert_eq!(_version_error(config), Some(ParseVersionError::UnexpectedLane), "{tool}");
		}
	}

	#[test]
	fn rejects_empty_version() {
		let tools = indoc! {r#"
		"github:owner/repo" = ""
		"core:java" = "temurin-"
		"#};
		for tool in tools.lines() {
			let config = _config("outpost.toml", &format!("[tools]\n{tool}"));
			assert_eq!(_version_error(config), Some(ParseVersionError::EmptyVersion), "{tool}");
		}
	}

	#[test]
	fn rejects_invalid_exposed() {
		let body = indoc! {r#"
		[tools]
		"github:owner/repo" = { version = "1", exposed = ["tool", ""] }
		"#};
		let config = _config("outpost.toml", body);
		assert!(matches!(requests(&[config]), Err(ToolRequestError::InvalidExposed { .. })));
	}

	#[test]
	fn rejects_invalid_rename_shims() {
		for rename_shims in [r#"{ "" = "tool" }"#, r#"{ "tool" = "bin/tool" }"#] {
			let body = formatdoc! {r#"
			[tools]
			"github:owner/repo" = {{ version = "1", rename_shims = {rename_shims} }}
			"#};
			let config = _config("outpost.toml", &body);
			assert!(matches!(requests(&[config]), Err(ToolRequestError::InvalidRenameShims { .. })), "{rename_shims}");
		}
	}
}

#[cfg(test)]
mod search_paths_tests {
	use indoc::{formatdoc, indoc};

	use super::tests::_config;
	use super::*;

	#[test]
	fn parses_search_paths() {
		let body = indoc! {r#"
		[tools]
		"github:owner/mixed" = { version = "1", search_paths = [".", "./bin"] }
		"github:owner/nested" = { version = "1", search_paths = ["./bin", "lib/bin"] }
		"github:owner/root" = { version = "1", search_paths = ["."] }
		"github:owner/unset" = { version = "1", search_paths = [] }
		"#};
		let config = _config("outpost.toml", body);
		let requests = requests(&[config]).unwrap();
		let search_paths: Vec<_> = requests.iter().map(|request| request.tool.search_paths()).collect();
		// dots are dropped so . is the install root and an empty list keeps the default
		let expected: [&[PathBuf]; 4] = [
			&[PathBuf::new(), PathBuf::from("bin")],
			&[PathBuf::from("bin"), PathBuf::from("lib/bin")],
			&[PathBuf::new()],
			&[PathBuf::new()],
		];
		assert_eq!(search_paths, expected);
	}

	#[test]
	fn rejects_invalid_search_paths() {
		for search_paths in [r#"[""]"#, r#"["../bin"]"#, r#"["bin/.."]"#, r#"["/opt"]"#] {
			let body = formatdoc! {r#"
			[tools]
			"github:owner/repo" = {{ version = "1", search_paths = {search_paths} }}
			"#};
			let config = _config("outpost.toml", &body);
			assert!(matches!(requests(&[config]), Err(ToolRequestError::InvalidSearchPaths { .. })), "{search_paths}");
		}
	}
}

#[cfg(test)]
mod java_tests {
	use indoc::formatdoc;

	use super::tests::_config;
	use super::*;

	fn _request(version: Version) -> ToolRequest {
		ToolRequest {
			origin: PathBuf::from("outpost.toml"),
			scope: ConfigScope::Project,
			lock_path: PathBuf::from("outpost.lock"),
			tool: RequestedTool::Java(JavaRequest {
				distribution: JavaDistribution::Temurin,
				version,
				search_paths: java::search_paths(),
			}),
		}
	}

	#[test]
	fn parses_java_distributions() {
		for (input, version) in [
			(r#""temurin-21""#, Version::parse("21")),
			(r#""temurin-latest""#, Version::Latest),
			(r#""=temurin-21.0.13.1+2""#, Version::Exact("21.0.13.1+2".to_owned())),
			(r#"{ version = "temurin-21" }"#, Version::parse("21")),
		] {
			let body = formatdoc! {r#"
			[tools]
			"core:java" = {input}
			"#};
			let config = _config("outpost.toml", &body);
			assert_eq!(requests(&[config]).unwrap(), vec![_request(version)], "{input}");
		}
	}
}

#[cfg(test)]
mod python_tests {
	use indoc::indoc;

	use super::tests::_config;
	use super::*;

	fn _request(variant: PythonVariant, version: Version) -> ToolRequest {
		ToolRequest {
			origin: PathBuf::from("outpost.toml"),
			scope: ConfigScope::Project,
			lock_path: PathBuf::from("outpost.lock"),
			tool: RequestedTool::Python(PythonRequest {
				variant,
				version,
				x86_64_level: PythonX86_64Level::V1,
				search_paths: python::search_paths(variant),
			}),
		}
	}

	#[test]
	fn parses_python_variants() {
		let body = indoc! {r#"
		[tools]
		"core:python" = "3.14"
		"core:python+freethreaded" = "3.14"
		"core:python+freethreaded+debug" = { version = "3.14" }
		"#};
		let config = _config("outpost.toml", body);
		let version = Version::parse("3.14");
		assert_eq!(requests(&[config]).unwrap(), vec![
			_request(PythonVariant::Default, version.clone()),
			_request(PythonVariant::Freethreaded, version.clone()),
			_request(PythonVariant::FreethreadedDebug, version),
		]);
	}

	#[test]
	fn replaces_default_search_paths() {
		let body = indoc! {r#"
		[tools]
		"core:python+debug" = "3.14"
		"core:python+freethreaded+debug" = { version = "3.14", search_paths = ["install/bin"] }
		"#};
		let config = _config("outpost.toml", body);
		let requests = requests(&[config]).unwrap();
		// debug builds default to the install folder of the full archive
		assert_eq!(requests[0].tool.search_paths(), [PathBuf::from("install")]);
		assert_eq!(requests[1].tool.search_paths(), [PathBuf::from("install/bin")]);
	}
}

#[cfg(test)]
mod requests_set_tests {
	use super::tests::_request;
	use super::*;

	#[test]
	fn groups_requests_by_tool_and_lock() {
		let requests = vec![
			ToolRequest {
				origin: PathBuf::from("a.toml"),
				.._request("owner/repo", "", Version::parse("1.2.3"))
			},
			ToolRequest {
				origin: PathBuf::from("b.toml"),
				.._request("owner/repo", "", Version::parse("1.2.3"))
			},
			ToolRequest {
				origin: PathBuf::from("c.toml"),
				.._request("owner/repo", "", Version::parse("2.0.0"))
			},
			ToolRequest {
				origin: PathBuf::from("d.toml"),
				lock_path: PathBuf::from("other.lock"),
				.._request("owner/repo", "", Version::parse("1.2.3"))
			},
		];
		let sets = ToolRequestSet::from_requests(&requests);
		assert_eq!(sets.len(), 3);
		assert_eq!(sets[0].tool, _request("owner/repo", "", Version::parse("1.2.3")).tool);
		assert_eq!(sets[0].origins, vec![PathBuf::from("a.toml"), PathBuf::from("b.toml")]);
		assert_eq!(sets[0].lock_paths, vec![PathBuf::from("outpost.lock")]);
		assert_eq!(sets[1].tool, _request("owner/repo", "", Version::parse("2.0.0")).tool);
		assert_eq!(sets[1].origins, vec![PathBuf::from("c.toml")]);
		// the same tool in another lock is checked on its own
		assert_eq!(sets[2].tool, _request("owner/repo", "", Version::parse("1.2.3")).tool);
		assert_eq!(sets[2].origins, vec![PathBuf::from("d.toml")]);
		assert_eq!(sets[2].lock_paths, vec![PathBuf::from("other.lock")]);
	}
}
