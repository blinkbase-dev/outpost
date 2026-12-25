use std::collections::BTreeMap;
use std::fmt;
use std::path::{Component, Path, PathBuf};

use indexmap::IndexMap;
use reqwest::Url;

use super::tool_spec::{
	AquaIdentity,
	GithubIdentity,
	Identity,
	JavaIdentity,
	NodeIdentity,
	NpmIdentity,
	ParseVersionError,
	PypiIdentity,
	PythonIdentity,
	RustIdentity,
	ToolKey,
	parse_github_version,
	parse_java_version,
	parse_native_version,
	parse_plain_version,
};
use super::version::Version;
use crate::backend::{java, npm, pypi, python, rust};
use crate::config::loader::{ConfigFile, ConfigScope, ToolOptions, ToolTable};

pub(crate) fn requests(files: &[ConfigFile]) -> Result<Vec<ToolRequest>, ToolRequestError> {
	// files are ordered closest first so the reverse walk lets closer files override farther ones
	let mut config_env = BTreeMap::new();
	// registered configs belong to other projects so their shared variables are left out
	for file in files.iter().rev().filter(|file| file.scope != ConfigScope::Registered) {
		_merge_env(&file.path, &file.config.env, &mut config_env)?;
	}
	let mut requests = Vec::new();
	for file in files {
		for (key, tool) in &file.config.tools {
			// variables set on a tool override the shared ones
			let mut env = config_env.clone();
			if let Some(tool_env) = tool.options.env() {
				_merge_env(&file.path, tool_env, &mut env)?;
			}
			let tool = RequestedTool::parse(&file.path, key, tool, &env)?;
			requests.push(ToolRequest {
				config_path: file.path.clone(),
				scope: file.scope,
				lock_path: file.lock_path.clone(),
				env,
				tool,
			});
		}
	}
	Ok(requests)
}

fn _merge_env(path: &Path, overrides: &IndexMap<String, String>, env: &mut BTreeMap<String, String>) -> Result<(), ToolRequestError> {
	// overrides keep file order and each one is merged right away so later ones can read it
	for (name, value) in overrides {
		// the os rejects empty names, '=' in names, and null characters anywhere
		if name.is_empty() || name.contains(['=', '\0']) || value.contains('\0') {
			return Err(ToolRequestError::InvalidEnv {
				path: path.to_path_buf(),
				name: name.clone(),
			});
		}
		// a variable reads the value merged so far and falls back to the process environment
		let lookup = |variable: &str| match env.get(variable).cloned().or_else(|| std::env::var(variable).ok()) {
			Some(value) => Ok(Some(value)),
			None => Err(()),
		};
		// a leading ~ is the home directory and stays as is when it cannot be found
		let home_dir = || std::env::home_dir()?.into_os_string().into_string().ok();
		let value = shellexpand::full_with_context(value, home_dir, lookup).map_err(|error| ToolRequestError::UndefinedEnv {
			path: path.to_path_buf(),
			name: name.clone(),
			variable: error.var_name.to_string(),
		})?;
		env.insert(name.clone(), value.into_owned());
	}
	Ok(())
}

#[derive(Debug, PartialEq)]
pub(crate) struct ToolRequest {
	pub(crate) config_path: PathBuf,
	pub(crate) scope: ConfigScope,
	pub(crate) lock_path: PathBuf,
	pub(crate) env: BTreeMap<String, String>,
	pub(crate) tool: RequestedTool,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum RequestedTool {
	Aqua(AquaRequest),
	Github(GithubRequest),
	Java(JavaRequest),
	Node(NodeRequest),
	Npm(NpmRequest),
	Python(PythonRequest),
	Pypi(PypiRequest),
	Rust(RustRequest),
}

impl RequestedTool {
	pub(crate) fn identity(&self) -> Identity {
		match self {
			Self::Aqua(req) => Identity::Aqua(req.identity.clone()),
			Self::Github(req) => Identity::Github(req.identity.clone()),
			Self::Java(req) => Identity::Java(req.identity.clone()),
			Self::Node(req) => Identity::Node(req.identity.clone()),
			Self::Npm(req) => Identity::Npm(req.identity.clone()),
			Self::Python(req) => Identity::Python(req.identity.clone()),
			Self::Pypi(req) => Identity::Pypi(req.identity.clone()),
			Self::Rust(req) => Identity::Rust(req.identity.clone()),
		}
	}

	pub(crate) fn search_paths(&self) -> &[PathBuf] {
		match self {
			Self::Aqua(_) => &[], // the lock lists the files, so there is nothing to search
			Self::Github(req) => &req.search_paths,
			Self::Java(req) => &req.search_paths,
			Self::Node(req) => &req.search_paths,
			Self::Npm(req) => &req.search_paths,
			Self::Python(req) => &req.search_paths,
			Self::Pypi(req) => &req.search_paths,
			Self::Rust(req) => &req.search_paths,
		}
	}

	pub(crate) fn expose(&self) -> Option<&[String]> {
		match self {
			Self::Aqua(req) => req.expose.as_deref(),
			Self::Github(req) => req.expose.as_deref(),
			Self::Pypi(req) => req.expose.as_deref(),
			Self::Java(_) | Self::Node(_) | Self::Npm(_) | Self::Python(_) | Self::Rust(_) => None,
		}
	}

	fn parse(path: &Path, key: &str, tool: &ToolTable, env: &BTreeMap<String, String>) -> Result<Self, ToolRequestError> {
		let invalid_version = |error| ToolRequestError::Version {
			path: path.to_path_buf(),
			key: key.to_owned(),
			error,
		};
		match (&tool.key, &tool.options) {
			(ToolKey::Aqua { name }, ToolOptions::Aqua(table)) => Ok(Self::Aqua(AquaRequest {
				identity: AquaIdentity {
					name: name.clone(),
					vars: table.vars.clone().unwrap_or_default(),
					requested: parse_plain_version(&table.version).map_err(invalid_version)?,
				},
				expose: _expose_patterns(path, key, table.expose.as_deref())?,
				rename_shims: _rename_shims(path, key, table.rename_shims.as_ref())?,
			})),
			(ToolKey::Github { full_name }, ToolOptions::Github(table)) => {
				let (lane, version) = parse_github_version(&table.version).map_err(invalid_version)?;
				let version = version.ok_or_else(|| invalid_version(ParseVersionError::EmptyVersion))?;
				let search_paths = _search_paths(path, key, table.search_paths.as_deref(), || vec![PathBuf::new()])?;
				let expose = _expose_patterns(path, key, table.expose.as_deref())?;
				let rename_shims = _rename_shims(path, key, table.rename_shims.as_ref())?;
				Ok(Self::Github(GithubRequest {
					identity: GithubIdentity {
						api_url: table.api_url.clone(),
						full_name: full_name.clone(),
						lane: lane.to_owned(),
						requested: version,
					},
					search_paths,
					expose,
					rename_shims,
				}))
			}
			(ToolKey::Java, ToolOptions::Java(table)) => {
				let (distribution, version) = parse_java_version(&table.version).map_err(invalid_version)?;
				let version = version.ok_or_else(|| invalid_version(ParseVersionError::EmptyVersion))?;
				Ok(Self::Java(JavaRequest {
					identity: JavaIdentity {
						distribution,
						requested: version,
					},
					search_paths: _search_paths(path, key, table.search_paths.as_deref(), java::search_paths)?,
				}))
			}
			(ToolKey::Node, ToolOptions::Node(table)) => Ok(Self::Node(NodeRequest {
				identity: NodeIdentity {
					requested: parse_plain_version(&table.version).map_err(invalid_version)?,
				},
				search_paths: _search_paths(path, key, table.search_paths.as_deref(), || vec![PathBuf::new()])?,
			})),
			(ToolKey::Npm { name }, ToolOptions::Npm(table)) => Ok(Self::Npm(NpmRequest {
				identity: NpmIdentity {
					git: _git_url(table.git.as_ref()),
					registry: _registry_url(path, key, table.registry.as_ref(), env.get_key_value("NPM_CONFIG_REGISTRY"))?,
					name: name.clone(),
					allow_scripts: table.allow_scripts,
					requested: _git_or_version(path, key, table.git.as_ref(), table.version.as_deref())?,
				},
				search_paths: _search_paths(path, key, table.search_paths.as_deref(), npm::search_paths)?,
			})),
			(&ToolKey::Python { variant }, ToolOptions::Python(table)) => Ok(Self::Python(PythonRequest {
				identity: PythonIdentity {
					variant,
					x86_64_level: table.x86_64_level.unwrap_or_default(), // v1 is the baseline so leaving the level out asks for the same build
					requested: parse_plain_version(&table.version).map_err(invalid_version)?,
				},
				search_paths: _search_paths(path, key, table.search_paths.as_deref(), || python::search_paths(variant))?,
			})),
			(ToolKey::Pypi { name }, ToolOptions::Pypi(table)) => {
				let mut extras = Vec::new();
				// extras go into the requirement line so anything else could change its meaning
				for extra in table.extras.iter().flatten() {
					if !pypi::is_valid_name(extra) {
						return Err(ToolRequestError::InvalidPypiExtra {
							path: path.to_path_buf(),
							key: key.to_owned(),
							extra: extra.clone(),
						});
					}
					extras.push(pypi::normalize_name(extra));
				}
				// sorted so the order they are listed in does not change the identity
				extras.sort();
				extras.dedup();
				Ok(Self::Pypi(PypiRequest {
					identity: PypiIdentity {
						git: _git_url(table.git.as_ref()),
						index: _registry_url(path, key, table.index.as_ref(), env.get_key_value("UV_DEFAULT_INDEX"))?,
						name: name.clone(),
						extras,
						requested: _git_or_version(path, key, table.git.as_ref(), table.version.as_deref())?,
					},
					search_paths: _search_paths(path, key, table.search_paths.as_deref(), pypi::search_paths)?,
					expose: table.expose.as_ref().map(|names| names.iter().map(|name| pypi::normalize_name(name)).collect()),
				}))
			}
			(ToolKey::Rust, ToolOptions::Rust(table)) => {
				// sorted so the order they are listed in does not change the identity
				let sorted = |names: &Option<Vec<String>>| {
					let mut names = names.clone().unwrap_or_default();
					names.sort();
					names.dedup();
					names
				};
				Ok(Self::Rust(RustRequest {
					identity: RustIdentity {
						profile: table.profile.unwrap_or_default(),
						components: sorted(&table.components),
						targets: sorted(&table.targets),
						requested: parse_plain_version(&table.version).map_err(invalid_version)?,
					},
					search_paths: _search_paths(path, key, table.search_paths.as_deref(), rust::search_paths)?,
				}))
			}
			_ => unreachable!("the loader picks the options from the key"),
		}
	}
}

// the lock never holds credentials, git reads them from its own settings
fn _git_url(option: Option<&Url>) -> Option<Url> {
	let mut url = option?.clone();
	// an ssh user such as git is the login name the server expects, not a secret
	if !url.scheme().ends_with("ssh") {
		let _ = url.set_username("");
	}
	let _ = url.set_password(None);
	Some(url)
}

// a git url carries its own ref, so git tools have no version
fn _git_or_version(path: &Path, key: &str, git: Option<&Url>, version: Option<&str>) -> Result<Version, ToolRequestError> {
	match (git, version) {
		(Some(_), None) => Ok(Version::Latest),
		(Some(_), Some(_)) => Err(ToolRequestError::VersionWithGit {
			path: path.to_path_buf(),
			key: key.to_owned(),
		}),
		(None, version) => parse_native_version(version.unwrap_or_default()).map_err(|error| ToolRequestError::Version {
			path: path.to_path_buf(),
			key: key.to_owned(),
			error,
		}),
	}
}

// a url set in env is recorded too because the package manager is always given the locked one
fn _registry_url(path: &Path, key: &str, option: Option<&Url>, variable: Option<(&String, &String)>) -> Result<Option<Url>, ToolRequestError> {
	let mut url = match (option, variable) {
		(Some(url), _) => url.clone(),
		(None, Some((name, value))) => {
			let invalid = || ToolRequestError::InvalidRegistryUrl {
				path: path.to_path_buf(),
				key: key.to_owned(),
				variable: name.clone(),
			};
			let mut url = Url::parse(value).map_err(|_| invalid())?;
			url.path_segments_mut().map_err(|()| invalid())?.pop_if_empty();
			url
		}
		(None, None) => return Ok(None),
	};
	// the lock never holds credentials, package managers read them from their own settings
	let _ = url.set_username("");
	let _ = url.set_password(None);
	Ok(Some(url))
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

fn _expose_patterns(path: &Path, key: &str, expose: Option<&[String]>) -> Result<Option<Vec<String>>, ToolRequestError> {
	// reject blank patterns since they cannot match a binary
	if expose.into_iter().flatten().any(|pattern| pattern.trim().is_empty()) {
		return Err(ToolRequestError::InvalidExpose {
			path: path.to_path_buf(),
			key: key.to_owned(),
		});
	}
	Ok(expose.map(<[String]>::to_vec))
}

// sources are globs matched against command names for aqua or install-relative paths for github, targets are plain shim names
fn _rename_shims(path: &Path, key: &str, rename_shims: Option<&BTreeMap<String, String>>) -> Result<Option<BTreeMap<String, String>>, ToolRequestError> {
	for (source, target) in rename_shims.into_iter().flatten() {
		if source.trim().is_empty() || target.trim().is_empty() || !_is_plain_name(target) {
			return Err(ToolRequestError::InvalidRenameShims {
				path: path.to_path_buf(),
				key: key.to_owned(),
			});
		}
	}
	Ok(rename_shims.cloned())
}

fn _is_plain_name(name: &str) -> bool {
	let mut components = Path::new(name).components();
	matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AquaRequest {
	pub(crate) identity: AquaIdentity,
	pub(crate) expose: Option<Vec<String>>,
	pub(crate) rename_shims: Option<BTreeMap<String, String>>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct GithubRequest {
	pub(crate) identity: GithubIdentity,
	pub(crate) search_paths: Vec<PathBuf>,
	pub(crate) expose: Option<Vec<String>>,
	pub(crate) rename_shims: Option<BTreeMap<String, String>>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct JavaRequest {
	pub(crate) identity: JavaIdentity,
	pub(crate) search_paths: Vec<PathBuf>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct NodeRequest {
	pub(crate) identity: NodeIdentity,
	pub(crate) search_paths: Vec<PathBuf>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct NpmRequest {
	pub(crate) identity: NpmIdentity,
	pub(crate) search_paths: Vec<PathBuf>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PythonRequest {
	pub(crate) identity: PythonIdentity,
	pub(crate) search_paths: Vec<PathBuf>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PypiRequest {
	pub(crate) identity: PypiIdentity,
	pub(crate) search_paths: Vec<PathBuf>,
	pub(crate) expose: Option<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RustRequest {
	pub(crate) identity: RustIdentity,
	pub(crate) search_paths: Vec<PathBuf>,
}

#[derive(Debug)]
pub(crate) enum ToolRequestError {
	Version { path: PathBuf, key: String, error: ParseVersionError },
	VersionWithGit { path: PathBuf, key: String },
	InvalidPypiExtra { path: PathBuf, key: String, extra: String },
	InvalidRegistryUrl { path: PathBuf, key: String, variable: String },
	InvalidSearchPaths { path: PathBuf, key: String },
	InvalidExpose { path: PathBuf, key: String },
	InvalidRenameShims { path: PathBuf, key: String },
	InvalidEnv { path: PathBuf, name: String },
	UndefinedEnv { path: PathBuf, name: String, variable: String },
}

impl fmt::Display for ToolRequestError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Version { path, key, error } => write!(f, "invalid version for '{key}' from '{}':\n{error}", path.display()),
			Self::VersionWithGit { path, key } => write!(
				f,
				"'version' and 'git' cannot be set together for '{key}' from '{}': put the ref in the git url instead",
				path.display()
			),
			Self::InvalidPypiExtra { path, key, extra } => write!(f, "invalid extra '{extra}' for '{key}' from '{}'", path.display()),
			Self::InvalidRegistryUrl { path, key, variable } => write!(
				f,
				"invalid '{variable}' for '{key}' from '{}': expected a url with a scheme such as https://",
				path.display()
			),
			Self::InvalidSearchPaths { path, key } => write!(
				f,
				"invalid 'search_paths' for '{key}' from '{}': expected relative paths inside the install folder",
				path.display()
			),
			Self::InvalidExpose { path, key } => write!(f, "invalid 'expose' for '{key}' from '{}': expected non-empty patterns", path.display()),
			Self::InvalidRenameShims { path, key } => write!(
				f,
				"invalid 'rename_shims' for '{key}' from '{}': expected non-empty path patterns and plain shim names",
				path.display()
			),
			Self::InvalidEnv { path, name } => write!(
				f,
				"invalid env '{name}' from '{}': expected a non-empty name without '=' and no null characters",
				path.display()
			),
			Self::UndefinedEnv { path, name, variable } => write!(f, "invalid env '{name}' from '{}': '{variable}' is not defined", path.display()),
		}
	}
}

impl std::error::Error for ToolRequestError {}

#[cfg(test)]
mod tests {
	use indoc::{formatdoc, indoc};

	use super::*;
	use crate::backend::_fixtures::{gh_identity, gh_request};
	use crate::config::loader::Config;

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
		assert_eq!(requests(&[config]).unwrap(), vec![gh_request(gh_identity("owner/repo", "latest"))]);
	}

	#[test]
	fn parses_exact() {
		let body = indoc! {r#"
		[tools]
		"github:owner/repo" = "=0.26.0"
		"#};
		let config = _config("outpost.toml", body);
		assert_eq!(requests(&[config]).unwrap(), vec![gh_request(gh_identity("owner/repo", "=0.26.0"))]);
	}

	#[test]
	fn parses_lanes() {
		let body = indoc! {r#"
		[tools]
		"github:owner/repo" = "=cli/1.2.3"
		"#};
		let config = _config("outpost.toml", body);
		assert_eq!(requests(&[config]).unwrap(), vec![gh_request(gh_identity("owner/repo", "=cli/1.2.3"))]);
		let body = indoc! {r#"
		[tools]
		"github:owner/repo" = "tool-10"
		"#};
		let config = _config("outpost.toml", body);
		assert_eq!(requests(&[config]).unwrap(), vec![gh_request(gh_identity("owner/repo", "tool-10"))]);
	}

	#[test]
	fn parses_dotted_full_name() {
		let body = indoc! {r#"
		[tools]
		"github:owner/repo.js" = "latest"
		"#};
		let config = _config("outpost.toml", body);
		assert_eq!(requests(&[config]).unwrap(), vec![gh_request(gh_identity("owner/repo.js", "latest"))]);
	}

	#[test]
	fn parses_table_form() {
		let body = indoc! {r#"
		[tools]
		"github:owner/repo" = { version = "=0.26.0" }
		"github:owner/other" = { version = "=0.26.0", api_url = "http://127.0.0.1:8080", expose = ["tool", "bin/*"], rename_shims = { "tool_*" = "tool" } }
		"#};
		let config = _config("outpost.toml", body);
		let mut other = gh_request(gh_identity("owner/other", "=0.26.0"));
		let RequestedTool::Github(req) = &mut other.tool else {
			panic!("expected a github request");
		};
		req.identity.api_url = Some("http://127.0.0.1:8080".parse().unwrap());
		req.expose = Some(vec!["tool".to_owned(), "bin/*".to_owned()]);
		req.rename_shims = Some(BTreeMap::from([("tool_*".to_owned(), "tool".to_owned())]));
		assert_eq!(requests(&[config]).unwrap(), vec![other, gh_request(gh_identity("owner/repo", "=0.26.0"))]);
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
		let mut system_request = gh_request(gh_identity("owner/repo", "1"));
		system_request.config_path = PathBuf::from("system/outpost.toml");
		let mut project_request = gh_request(gh_identity("owner/repo", "2"));
		project_request.config_path = PathBuf::from("project/outpost.toml");
		// the same request from another file is still a separate request
		let mut nested_request = gh_request(gh_identity("owner/repo", "1"));
		nested_request.config_path = PathBuf::from("project/nested/outpost.toml");
		let expected = vec![system_request, project_request, nested_request];
		assert_eq!(requests(&[system, project, nested]).unwrap(), expected);
	}

	#[test]
	fn rejects_empty_version() {
		let tools = indoc! {r#"
		"github:owner/repo" = ""
		"core:java" = "temurin-"
		"npm:tool" = { allow_scripts = true }
		"pypi:tool" = { extras = ["socks"] }
		"#};
		for tool in tools.lines() {
			let config = _config("outpost.toml", &format!("[tools]\n{tool}"));
			assert_eq!(_version_error(config), Some(ParseVersionError::EmptyVersion), "{tool}");
		}
	}

	#[test]
	fn rejects_invalid_expose() {
		let body = indoc! {r#"
		[tools]
		"github:owner/repo" = { version = "1", expose = ["tool", ""] }
		"#};
		let config = _config("outpost.toml", body);
		assert!(matches!(requests(&[config]), Err(ToolRequestError::InvalidExpose { .. })));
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
mod env_tests {
	use indoc::indoc;

	use super::tests::_config;
	use super::*;

	#[test]
	fn merges_and_expands_env() {
		let project_body = indoc! {r#"
		[tools]
		"github:owner/one" = { version = "1", env = { SHARED = "tool", C = "${A}" } }
		"github:owner/two" = "1"

		[env]
		B = "x"
		A = "${B}/y"
		DEFAULTED = "${TEST_UNDEFINED:-d}"
		HOME_DIR = "~/a"
		SHARED = "project"
		X = "${X}:near"
		"#};
		let project = _config("project/outpost.toml", project_body);
		let system_body = indoc! {r#"
		[env]
		SHARED = "system"
		X = "far"
		"#};
		let system = _config("system/outpost.toml", system_body);
		let registered_body = indoc! {r#"
		[tools]
		"github:owner/three" = { version = "1", env = { OWN = "kept" } }

		[env]
		LEAK = "yes"
		"#};
		let mut registered = _config("registered/outpost.toml", registered_body);
		registered.scope = ConfigScope::Registered;
		let requests = requests(&[project, system, registered]).unwrap();
		let home_dir = format!("{}/a", std::env::home_dir().unwrap().display());
		// entries read the ones above them and a variable reading itself gets the farther value
		let shared = BTreeMap::from([
			("A", "x/y"),
			("B", "x"),
			("DEFAULTED", "d"),
			("HOME_DIR", home_dir.as_str()),
			("SHARED", "project"),
			("X", "far:near"),
		]);
		let mut one = shared.clone();
		one.extend([("C", "x/y"), ("SHARED", "tool")]);
		let mut three = shared.clone();
		three.extend([("OWN", "kept")]);
		let env = |index: usize| -> BTreeMap<&str, &str> { requests[index].env.iter().map(|(name, value)| (name.as_str(), value.as_str())).collect() };
		assert_eq!(requests.len(), 3);
		assert_eq!(env(0), one);
		assert_eq!(env(1), shared);
		// a registered config keeps its tool env but its shared variables reach no one
		assert_eq!(env(2), three);
	}

	#[test]
	fn rejects_invalid_env() {
		let entries = indoc! {r#"
		"" = "v"
		"A=B" = "v"
		A = "\u0000"
		"#};
		for entry in entries.lines() {
			let config = _config("outpost.toml", &format!("[env]\n{entry}"));
			assert!(matches!(requests(&[config]), Err(ToolRequestError::InvalidEnv { .. })), "{entry}");
		}
		let entries = indoc! {r#"
		A = "${TEST_UNDEFINED}"
		"#};
		for entry in entries.lines() {
			let config = _config("outpost.toml", &format!("[env]\n{entry}"));
			assert!(matches!(requests(&[config]), Err(ToolRequestError::UndefinedEnv { .. })), "{entry}");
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
mod aqua_tests {
	use indoc::indoc;

	use super::tests::_config;
	use super::*;
	use crate::backend::_fixtures::aqua_request;

	#[test]
	fn parses_aqua_requests() {
		let body = indoc! {r#"
		[tools]
		"aqua:codeberg.org/mergiraf/mergiraf" = "latest"
		"aqua:owner/tool" = { version = "=1.0.0", vars = { channel = "stable" }, expose = ["tool"], rename_shims = { "tool" = "renamed" } }
		"#};
		let config = _config("outpost.toml", body);
		let mergiraf = aqua_request(AquaIdentity {
			name: "codeberg.org/mergiraf/mergiraf".to_owned(),
			vars: BTreeMap::new(),
			requested: Version::Latest,
		});
		let mut tool = aqua_request(AquaIdentity {
			name: "owner/tool".to_owned(),
			vars: BTreeMap::from([("channel".to_owned(), "stable".to_owned())]),
			requested: Version::Exact("1.0.0".to_owned()),
		});
		let RequestedTool::Aqua(req) = &mut tool.tool else {
			panic!("expected an aqua request");
		};
		req.expose = Some(vec!["tool".to_owned()]);
		req.rename_shims = Some(BTreeMap::from([("tool".to_owned(), "renamed".to_owned())]));
		assert_eq!(requests(&[config]).unwrap(), vec![mergiraf, tool]);
	}
}

#[cfg(test)]
mod java_tests {
	use indoc::formatdoc;

	use super::tests::_config;
	use super::*;
	use crate::backend::java::JavaDistribution;

	fn _request(version: Version) -> ToolRequest {
		ToolRequest {
			config_path: PathBuf::from("outpost.toml"),
			scope: ConfigScope::Project,
			lock_path: PathBuf::from("outpost.lock"),
			env: Default::default(),
			tool: RequestedTool::Java(JavaRequest {
				identity: JavaIdentity {
					distribution: JavaDistribution::Temurin,
					requested: version,
				},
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
mod npm_tests {
	use indoc::indoc;

	use super::tests::_config;
	use super::*;

	#[test]
	fn reads_git_without_credentials() {
		let body = indoc! {r#"
		[tools]
		"npm:one" = { git = "https://user:token@github.com/o/r#v1" }
		"npm:two" = { git = "git+ssh://git@github.com/o/r.git#v1" }
		"#};
		let config = _config("outpost.toml", body);
		let identities: Vec<_> = requests(&[config])
			.unwrap()
			.into_iter()
			.map(|request| match request.tool.identity() {
				Identity::Npm(identity) => (identity.git.map(String::from), identity.requested),
				_ => panic!("expected an npm identity"),
			})
			.collect();
		let expected = ["https://github.com/o/r#v1", "git+ssh://git@github.com/o/r.git#v1"];
		assert_eq!(identities, expected.map(|url| (Some(url.to_owned()), Version::Latest)));
	}

	#[test]
	fn rejects_version_with_git() {
		let body = indoc! {r#"
		[tools]
		"npm:tool" = { version = "1", git = "https://github.com/o/r" }
		"#};
		let config = _config("outpost.toml", body);
		assert!(matches!(requests(&[config]), Err(ToolRequestError::VersionWithGit { .. })));
	}

	#[test]
	fn reads_registry_from_option_then_env() {
		let body = indoc! {r#"
		[tools]
		"npm:one" = "1"
		"npm:two" = { version = "1", registry = "https://other.example.com/" }

		[env]
		NPM_CONFIG_REGISTRY = "https://user:token@mirror.example.com/npm/"
		"#};
		let config = _config("outpost.toml", body);
		let registries: Vec<_> = requests(&[config])
			.unwrap()
			.into_iter()
			.map(|request| match request.tool.identity() {
				Identity::Npm(identity) => identity.registry.map(String::from),
				_ => panic!("expected an npm identity"),
			})
			.collect();
		let expected = ["https://mirror.example.com/npm", "https://other.example.com/"];
		assert_eq!(registries, expected.map(|url| Some(url.to_owned())));
	}
}

#[cfg(test)]
mod python_tests {
	use indoc::indoc;

	use super::tests::_config;
	use super::*;
	use crate::backend::python::{PythonVariant, PythonX86_64Level};

	fn _request(variant: PythonVariant, version: Version) -> ToolRequest {
		ToolRequest {
			config_path: PathBuf::from("outpost.toml"),
			scope: ConfigScope::Project,
			lock_path: PathBuf::from("outpost.lock"),
			env: Default::default(),
			tool: RequestedTool::Python(PythonRequest {
				identity: PythonIdentity {
					variant,
					x86_64_level: PythonX86_64Level::V1,
					requested: version,
				},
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
mod pypi_tests {
	use indoc::{formatdoc, indoc};

	use super::tests::_config;
	use super::*;

	#[test]
	fn reads_index_from_option_then_env() {
		let body = indoc! {r#"
		[tools]
		"pypi:one" = "1"
		"pypi:two" = { version = "1", index = "https://other.example.com/simple" }

		[env]
		UV_DEFAULT_INDEX = "https://user:token@mirror.example.com/simple/"
		"#};
		let config = _config("outpost.toml", body);
		let indexes: Vec<_> = requests(&[config])
			.unwrap()
			.into_iter()
			.map(|request| match request.tool.identity() {
				Identity::Pypi(identity) => identity.index.map(String::from),
				_ => panic!("expected a pypi identity"),
			})
			.collect();
		let expected = ["https://mirror.example.com/simple", "https://other.example.com/simple"];
		assert_eq!(indexes, expected.map(|url| Some(url.to_owned())));
	}

	#[test]
	fn normalizes_extras() {
		let body = indoc! {r#"
		[tools]
		"pypi:tool" = { version = "1", extras = ["socks", "Socks", "a_b"] }
		"#};
		let config = _config("outpost.toml", body);
		let identity = requests(&[config]).unwrap().remove(0).tool.identity();
		let Identity::Pypi(identity) = identity else {
			panic!("expected a pypi identity");
		};
		assert_eq!(identity.extras, vec!["a-b".to_owned(), "socks".to_owned()]);
	}

	#[test]
	fn rejects_invalid_extras() {
		for extra in ["", "-socks", "socks,http2", "socks]"] {
			let body = formatdoc! {r#"
			[tools]
			"pypi:tool" = {{ version = "1", extras = ["{extra}"] }}
			"#};
			let config = _config("outpost.toml", &body);
			assert!(matches!(requests(&[config]), Err(ToolRequestError::InvalidPypiExtra { .. })), "{extra}");
		}
	}
}
