use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::{fmt, fs, io};

use indexmap::IndexMap;
use reqwest::Url;
use serde::Deserialize;
use serde::de::Error as _;

use super::locate::{self, ConfigPaths};
use super::toml::empty_as_none;
use crate::backend::python::PythonX86_64Level;
use crate::backend::rust::RustProfile;
use crate::tools::tool_spec::{ToolKey, ToolKeyError};

pub(crate) fn load(paths: &ConfigPaths, registered: &[PathBuf]) -> Result<Vec<ConfigFile>, LoadError> {
	let project = paths.project.iter().map(|path| (path, ConfigScope::Project));
	let system = paths.system.iter().map(|path| (path, ConfigScope::System));
	// earlier files take precedence
	let mut files = Vec::new();
	for (path, scope) in project.chain(system) {
		if let Some(config) = _read(path)? {
			files.push(ConfigFile {
				path: path.clone(),
				scope,
				lock_path: locate::lock_path(path),
				config,
			});
		}
	}
	// a registered path can point at a config that is already discovered
	for path in registered.iter().filter(|path| !paths.project.contains(path) && !paths.system.contains(path)) {
		if let Some(config) = _read(path)? {
			files.push(ConfigFile {
				path: path.clone(),
				scope: ConfigScope::Registered,
				lock_path: locate::lock_path(path),
				config,
			});
		}
	}
	Ok(files)
}

fn _read(path: &PathBuf) -> Result<Option<Config>, LoadError> {
	let content = match fs::read_to_string(path) {
		Ok(content) => content,
		Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(None),
		Err(source) => return Err(LoadError::Io { path: path.clone(), source }),
	};
	Config::parse(path, &content).map(Some)
}

pub(crate) struct ConfigFile {
	pub(crate) path: PathBuf,
	pub(crate) scope: ConfigScope,
	pub(crate) lock_path: PathBuf,
	pub(crate) config: Config,
}

// install locks only project and system configs
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ConfigScope {
	Project,
	System,
	Registered,
}

pub(crate) struct Config {
	pub(crate) tools: BTreeMap<String, ToolTable>,
	pub(crate) env: IndexMap<String, String>,
}

impl Config {
	pub(crate) fn parse(path: &Path, content: &str) -> Result<Self, LoadError> {
		let raw: RawConfig = toml::from_str(content).map_err(|source| LoadError::Parse {
			path: path.to_path_buf(),
			source,
		})?;
		let mut tools = BTreeMap::new();
		for (key, value) in raw.tools {
			let tool_key = ToolKey::parse(&key).map_err(|error| LoadError::Key {
				path: path.to_path_buf(),
				key: key.clone(),
				error,
			})?;
			let invalid = |source| LoadError::Options {
				path: path.to_path_buf(),
				key: key.clone(),
				source: Box::new(source),
			};
			// the tool key picks the options table and the shorthand form fills the same table
			let options = match &tool_key {
				ToolKey::Aqua { .. } => ToolOptions::Aqua(match value {
					toml::Value::String(version) => AquaOptionsTable { version, ..Default::default() },
					table => table.try_into().map_err(invalid)?,
				}),
				ToolKey::Github { .. } => {
					let mut options: GithubOptionsTable = match value {
						toml::Value::String(version) => GithubOptionsTable { version, ..Default::default() },
						table => table.try_into().map_err(invalid)?,
					};
					if let Some(url) = &mut options.api_url {
						let error = toml::de::Error::custom("api_url needs a scheme such as https://");
						url.path_segments_mut().map_err(|()| invalid(error))?.pop_if_empty();
					}
					ToolOptions::Github(options)
				}
				ToolKey::Java => ToolOptions::Java(match value {
					toml::Value::String(version) => JavaOptionsTable { version, ..Default::default() },
					table => table.try_into().map_err(invalid)?,
				}),
				ToolKey::Node => ToolOptions::Node(match value {
					toml::Value::String(version) => NodeOptionsTable { version, ..Default::default() },
					table => table.try_into().map_err(invalid)?,
				}),
				ToolKey::Npm { .. } => ToolOptions::Npm(match value {
					toml::Value::String(version) => NpmOptionsTable {
						version: Some(version),
						..Default::default()
					},
					table => table.try_into().map_err(invalid)?,
				}),
				ToolKey::Python { .. } => ToolOptions::Python(match value {
					toml::Value::String(version) => PythonOptionsTable { version, ..Default::default() },
					table => table.try_into().map_err(invalid)?,
				}),
				ToolKey::Pypi { .. } => {
					let mut options: PypiOptionsTable = match value {
						toml::Value::String(version) => PypiOptionsTable {
							version: Some(version),
							..Default::default()
						},
						table => table.try_into().map_err(invalid)?,
					};
					if let Some(url) = &mut options.index {
						let error = toml::de::Error::custom("index needs a scheme such as https://");
						url.path_segments_mut().map_err(|()| invalid(error))?.pop_if_empty();
					}
					ToolOptions::Pypi(options)
				}
				ToolKey::Rust => ToolOptions::Rust(match value {
					toml::Value::String(version) => RustOptionsTable { version, ..Default::default() },
					table => table.try_into().map_err(invalid)?,
				}),
			};
			tools.insert(key, ToolTable { key: tool_key, options });
		}
		Ok(Self { tools, env: raw.env })
	}
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
	#[serde(default)]
	tools: BTreeMap<String, toml::Value>,
	#[serde(default)]
	env: IndexMap<String, String>,
}

#[derive(Debug, PartialEq)]
pub(crate) struct ToolTable {
	pub(crate) key: ToolKey,
	pub(crate) options: ToolOptions,
}

#[derive(Debug, PartialEq)]
pub(crate) enum ToolOptions {
	Aqua(AquaOptionsTable),
	Github(GithubOptionsTable),
	Java(JavaOptionsTable),
	Node(NodeOptionsTable),
	Npm(NpmOptionsTable),
	Python(PythonOptionsTable),
	Pypi(PypiOptionsTable),
	Rust(RustOptionsTable),
}

impl ToolOptions {
	pub(crate) fn env(&self) -> Option<&IndexMap<String, String>> {
		match self {
			Self::Aqua(table) => table.env.as_ref(),
			Self::Github(table) => table.env.as_ref(),
			Self::Java(table) => table.env.as_ref(),
			Self::Node(table) => table.env.as_ref(),
			Self::Npm(table) => table.env.as_ref(),
			Self::Python(table) => table.env.as_ref(),
			Self::Pypi(table) => table.env.as_ref(),
			Self::Rust(table) => table.env.as_ref(),
		}
	}
}

#[derive(Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct AquaOptionsTable {
	pub(crate) version: String,
	#[serde(default)]
	pub(crate) vars: Option<BTreeMap<String, String>>,
	#[serde(default)]
	pub(crate) expose: Option<Vec<String>>,
	#[serde(default)]
	pub(crate) rename_shims: Option<BTreeMap<String, String>>,
	#[serde(default)]
	pub(crate) env: Option<IndexMap<String, String>>,
}

#[derive(Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct GithubOptionsTable {
	pub(crate) version: String,
	#[serde(default, with = "empty_as_none")]
	pub(crate) api_url: Option<Url>,
	#[serde(default)]
	pub(crate) search_paths: Option<Vec<String>>,
	#[serde(default)]
	pub(crate) expose: Option<Vec<String>>,
	#[serde(default)]
	pub(crate) rename_shims: Option<BTreeMap<String, String>>,
	#[serde(default)]
	pub(crate) env: Option<IndexMap<String, String>>,
}

#[derive(Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct JavaOptionsTable {
	pub(crate) version: String,
	#[serde(default)]
	pub(crate) search_paths: Option<Vec<String>>,
	#[serde(default)]
	pub(crate) env: Option<IndexMap<String, String>>,
}

#[derive(Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct NodeOptionsTable {
	pub(crate) version: String,
	#[serde(default)]
	pub(crate) search_paths: Option<Vec<String>>,
	#[serde(default)]
	pub(crate) env: Option<IndexMap<String, String>>,
}

#[derive(Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct NpmOptionsTable {
	#[serde(default)]
	pub(crate) version: Option<String>,
	#[serde(default, with = "empty_as_none")]
	pub(crate) git: Option<Url>,
	#[serde(default, with = "empty_as_none")]
	pub(crate) registry: Option<Url>,
	#[serde(default)]
	pub(crate) allow_scripts: bool,
	#[serde(default)]
	pub(crate) search_paths: Option<Vec<String>>,
	#[serde(default)]
	pub(crate) env: Option<IndexMap<String, String>>,
}

#[derive(Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct PythonOptionsTable {
	pub(crate) version: String,
	#[serde(default)]
	pub(crate) x86_64_level: Option<PythonX86_64Level>,
	#[serde(default)]
	pub(crate) search_paths: Option<Vec<String>>,
	#[serde(default)]
	pub(crate) env: Option<IndexMap<String, String>>,
}

#[derive(Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct PypiOptionsTable {
	#[serde(default)]
	pub(crate) version: Option<String>,
	#[serde(default, with = "empty_as_none")]
	pub(crate) git: Option<Url>,
	#[serde(default, with = "empty_as_none")]
	pub(crate) index: Option<Url>,
	#[serde(default)]
	pub(crate) extras: Option<Vec<String>>,
	#[serde(default)]
	pub(crate) search_paths: Option<Vec<String>>,
	#[serde(default)]
	pub(crate) expose: Option<Vec<String>>,
	#[serde(default)]
	pub(crate) env: Option<IndexMap<String, String>>,
}

#[derive(Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct RustOptionsTable {
	pub(crate) version: String,
	#[serde(default)]
	pub(crate) profile: Option<RustProfile>,
	#[serde(default)]
	pub(crate) components: Option<Vec<String>>,
	#[serde(default)]
	pub(crate) targets: Option<Vec<String>>,
	#[serde(default)]
	pub(crate) search_paths: Option<Vec<String>>,
	#[serde(default)]
	pub(crate) env: Option<IndexMap<String, String>>,
}

#[derive(Debug)]
pub(crate) enum LoadError {
	Io { path: PathBuf, source: io::Error },
	Parse { path: PathBuf, source: toml::de::Error },
	Key { path: PathBuf, key: String, error: ToolKeyError },
	Options { path: PathBuf, key: String, source: Box<toml::de::Error> },
}

impl fmt::Display for LoadError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Io { path, source } => write!(f, "failed to read '{}':\n{source}", path.display()),
			Self::Parse { path, source } => write!(f, "failed to parse '{}':\n{source}", path.display()),
			Self::Key { path, key, error } => write!(f, "invalid tool '{key}' from '{}':\n{error}", path.display()),
			Self::Options { path, key, source } => write!(f, "invalid options for '{key}' from '{}':\n{source}", path.display()),
		}
	}
}

impl std::error::Error for LoadError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		match self {
			Self::Io { source, .. } => Some(source),
			Self::Parse { source, .. } => Some(source),
			Self::Key { error, .. } => Some(error),
			Self::Options { source, .. } => Some(source.as_ref()),
		}
	}
}

#[cfg(test)]
mod tests {
	use std::fs;
	use std::path::Path;

	use indoc::indoc;

	use super::*;
	use crate::backend::python::PythonVariant;

	fn _config(dir: &Path, name: &str, tools: &str) -> PathBuf {
		let path = dir.join(name);
		fs::write(&path, format!("[tools]\n{tools}\n")).unwrap();
		path
	}

	fn _tools(tools: &str) -> Result<BTreeMap<String, ToolTable>, LoadError> {
		let tmp = tempfile::tempdir().unwrap();
		let path = _config(tmp.path(), "outpost.toml", tools);
		let paths = ConfigPaths {
			system: vec![path],
			..ConfigPaths::default()
		};
		Ok(load(&paths, &[])?.pop().unwrap().config.tools)
	}

	fn _version(tool: &ToolTable) -> &str {
		match &tool.options {
			ToolOptions::Aqua(table) => &table.version,
			ToolOptions::Github(table) => &table.version,
			ToolOptions::Java(table) => &table.version,
			ToolOptions::Node(table) => &table.version,
			ToolOptions::Npm(table) => table.version.as_deref().unwrap_or_default(),
			ToolOptions::Python(table) => &table.version,
			ToolOptions::Pypi(table) => table.version.as_deref().unwrap_or_default(),
			ToolOptions::Rust(table) => &table.version,
		}
	}

	#[test]
	fn loads_files_from_all_sources() {
		let tmp = tempfile::tempdir().unwrap();
		for dir in ["project", "system", "registered"] {
			fs::create_dir_all(tmp.path().join(dir)).unwrap();
		}
		let project = _config(&tmp.path().join("project"), "outpost.toml", r#""github:a/project" = "1""#);
		let system = _config(&tmp.path().join("system"), "outpost.toml", r#""github:a/system" = "2""#);
		let registered = _config(&tmp.path().join("registered"), "outpost.toml", r#""github:a/registered" = "3""#);
		let files = load(
			&ConfigPaths {
				system: vec![system.clone()],
				project: vec![project.clone()],
				..ConfigPaths::default()
			},
			std::slice::from_ref(&registered),
		)
		.unwrap();
		let scopes: Vec<ConfigScope> = files.iter().map(|file| file.scope).collect();
		let lock_paths: Vec<&Path> = files.iter().map(|file| file.lock_path.as_path()).collect();
		assert_eq!(files.len(), 3);
		assert_eq!(files[0].path, project);
		assert_eq!(files[1].path, system);
		assert_eq!(files[2].path, registered);
		assert_eq!(scopes, vec![ConfigScope::Project, ConfigScope::System, ConfigScope::Registered]);
		assert_eq!(lock_paths, vec![
			tmp.path().join("project/outpost.lock"),
			tmp.path().join("system/outpost.lock"),
			tmp.path().join("registered/outpost.lock")
		]);
		assert_eq!(_version(&files[0].config.tools["github:a/project"]), "1");
		assert_eq!(_version(&files[1].config.tools["github:a/system"]), "2");
		assert_eq!(_version(&files[2].config.tools["github:a/registered"]), "3");
	}

	#[test]
	fn loads_string_form() {
		let strings = indoc! {r#"
		"github:owner/repo" = "latest"
		"core:java" = "temurin-21"
		"core:node" = "26"
		"core:python" = "3.13"
		"#};
		let tables = indoc! {r#"
		"github:owner/repo" = { version = "latest" }
		"core:java" = { version = "temurin-21" }
		"core:node" = { version = "26" }
		"core:python" = { version = "3.13" }
		"#};
		assert_eq!(_tools(strings).unwrap(), _tools(tables).unwrap());
	}

	#[test]
	fn loads_table_form() {
		let tools = indoc! {r#"
		"github:owner/repo" = { version = "0.26.0", api_url = " http://127.0.0.1:8080/api/v3/ ", search_paths = ["bin"], expose = ["tool"], rename_shims = { "tool_*" = "tool" } }
		"core:java" = { version = "temurin-21", search_paths = ["home"] }
		"core:node" = { version = "26", search_paths = ["bin"] }
		"core:python+freethreaded+debug" = { version = "3.14", x86_64_level = "v3", search_paths = ["install"] }
		"#};
		let expected = BTreeMap::from([
			("github:owner/repo".to_owned(), ToolTable {
				key: ToolKey::Github {
					full_name: "owner/repo".to_owned(),
				},
				options: ToolOptions::Github(GithubOptionsTable {
					version: "0.26.0".to_owned(),
					api_url: Some("http://127.0.0.1:8080/api/v3".parse().unwrap()),
					search_paths: Some(vec!["bin".to_owned()]),
					expose: Some(vec!["tool".to_owned()]),
					rename_shims: Some(BTreeMap::from([("tool_*".to_owned(), "tool".to_owned())])),
					env: None,
				}),
			}),
			("core:java".to_owned(), ToolTable {
				key: ToolKey::Java,
				options: ToolOptions::Java(JavaOptionsTable {
					version: "temurin-21".to_owned(),
					search_paths: Some(vec!["home".to_owned()]),
					env: None,
				}),
			}),
			("core:node".to_owned(), ToolTable {
				key: ToolKey::Node,
				options: ToolOptions::Node(NodeOptionsTable {
					version: "26".to_owned(),
					search_paths: Some(vec!["bin".to_owned()]),
					env: None,
				}),
			}),
			("core:python+freethreaded+debug".to_owned(), ToolTable {
				key: ToolKey::Python {
					variant: PythonVariant::FreethreadedDebug,
				},
				options: ToolOptions::Python(PythonOptionsTable {
					version: "3.14".to_owned(),
					x86_64_level: Some(PythonX86_64Level::V3),
					search_paths: Some(vec!["install".to_owned()]),
					env: None,
				}),
			}),
		]);
		assert_eq!(_tools(tools).unwrap(), expected);
	}

	#[test]
	fn keeps_files_separate() {
		let tmp = tempfile::tempdir().unwrap();
		let project_inner = _config(tmp.path(), "inner.toml", concat!(r#""github:a/one" = "4""#, "\n", r#""github:a/three" = "3""#));
		let project_outer = _config(tmp.path(), "outer.toml", r#""github:a/one" = "3""#);
		let system_env = _config(tmp.path(), "outpost.dev.toml", r#""github:a/one" = "2""#);
		let system = _config(tmp.path(), "config.toml", concat!(r#""github:a/one" = "1""#, "\n", r#""github:a/two" = "1""#));
		let files = load(
			&ConfigPaths {
				system: vec![system_env, system],
				project: vec![project_inner, project_outer],
				..ConfigPaths::default()
			},
			&[],
		)
		.unwrap();
		assert_eq!(files.len(), 4);
		assert_eq!(files[0].config.tools.len(), 2);
		assert_eq!(_version(&files[0].config.tools["github:a/one"]), "4");
		assert_eq!(_version(&files[0].config.tools["github:a/three"]), "3");
		assert_eq!(files[1].config.tools.len(), 1);
		assert_eq!(_version(&files[1].config.tools["github:a/one"]), "3");
		assert_eq!(files[2].config.tools.len(), 1);
		assert_eq!(_version(&files[2].config.tools["github:a/one"]), "2");
		assert_eq!(files[3].config.tools.len(), 2);
		assert_eq!(_version(&files[3].config.tools["github:a/one"]), "1");
		assert_eq!(_version(&files[3].config.tools["github:a/two"]), "1");
	}

	#[test]
	fn skips_duplicate_registered_files() {
		let tmp = tempfile::tempdir().unwrap();
		let project = _config(tmp.path(), "project.toml", "");
		let system = _config(tmp.path(), "system.toml", "");
		let registered = _config(tmp.path(), "registered.toml", r#""github:a/registered" = "3""#);
		let paths = ConfigPaths {
			system: vec![system.clone()],
			project: vec![project.clone()],
			..ConfigPaths::default()
		};
		let files = load(&paths, &[project.clone(), system.clone(), registered.clone()]).unwrap();
		let loaded: Vec<&Path> = files.iter().map(|file| file.path.as_path()).collect();
		assert_eq!(loaded, vec![project.as_path(), system.as_path(), registered.as_path()]);
	}

	#[test]
	fn skips_missing_files() {
		let tmp = tempfile::tempdir().unwrap();
		let missing = tmp.path().join("missing.toml");
		let path = _config(tmp.path(), "outpost.toml", r#""github:owner/repo" = "latest""#);
		let files = load(
			&ConfigPaths {
				system: vec![missing],
				project: vec![path.clone()],
				..ConfigPaths::default()
			},
			&[],
		)
		.unwrap();
		assert_eq!(files.len(), 1);
		assert_eq!(files[0].path, path);
		assert_eq!(files[0].config.tools.len(), 1);
		assert_eq!(_version(&files[0].config.tools["github:owner/repo"]), "latest");
	}

	#[test]
	fn defaults_without_files() {
		let files = load(
			&ConfigPaths {
				system: vec![],
				project: vec![],
				..ConfigPaths::default()
			},
			&[],
		)
		.unwrap();
		assert!(files.is_empty());
	}

	#[test]
	fn rejects_invalid_file() {
		let tmp = tempfile::tempdir().unwrap();
		let path = tmp.path().join("outpost.toml");
		fs::write(&path, "[tools\n").unwrap();
		let result = load(
			&ConfigPaths {
				system: vec![path.clone()],
				project: vec![],
				..ConfigPaths::default()
			},
			&[],
		);
		let error = result.err().expect("expected a parse error");
		assert!(matches!(&error, LoadError::Parse { .. }));
		assert!(error.to_string().contains(&path.display().to_string()));
	}

	#[test]
	fn rejects_invalid_tool_options() {
		for tools in [
			r#""github:owner/repo" = { version = "1", token = "x" }"#,
			r#""github:owner/repo" = { version = "1", api_url = "localhost:8080" }"#,
			r#""core:python" = { version = "3.14", variant = "freethreaded" }"#,
			r#""core:python" = { version = "3.14", x86_64_level = "v5" }"#,
			r#""pypi:tool" = { version = "1", index = "localhost:8080" }"#,
		] {
			let error = _tools(tools).err().unwrap();
			assert!(matches!(error, LoadError::Options { .. }), "{tools}:\n{error}");
		}
	}
}
