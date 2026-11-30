use std::collections::BTreeMap;
use std::path::PathBuf;
use std::{fmt, fs, io};

use serde::Deserialize;

use super::locate::ConfigPaths;

pub(crate) fn load(paths: &ConfigPaths, registered: &[PathBuf]) -> Result<Vec<ConfigFile>, LoadError> {
	// a registered path can point at a config that is already discovered
	let registered = registered.iter().filter(|path| !paths.project.contains(path) && !paths.system.contains(path));
	// earlier files take precedence
	load_paths(paths.project.iter().chain(&paths.system).chain(registered))
}

pub(crate) fn load_paths<'a>(paths: impl IntoIterator<Item = &'a PathBuf>) -> Result<Vec<ConfigFile>, LoadError> {
	let mut files = Vec::new();
	for path in paths {
		let content = match fs::read_to_string(path) {
			Ok(content) => content,
			Err(source) if source.kind() == io::ErrorKind::NotFound => continue,
			Err(source) => return Err(LoadError::Io { path: path.clone(), source }),
		};
		let config = toml::from_str(&content).map_err(|source| LoadError::Parse { path: path.clone(), source })?;
		files.push(ConfigFile { path: path.clone(), config });
	}
	Ok(files)
}

pub(crate) struct ConfigFile {
	pub(crate) path: PathBuf,
	pub(crate) config: Config,
}

#[derive(Deserialize)]
#[serde(try_from = "RawConfig")]
pub(crate) struct Config {
	pub(crate) tools: BTreeMap<String, ToolOptions>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
	#[serde(default)]
	tools: BTreeMap<String, toml::Value>,
}

impl TryFrom<RawConfig> for Config {
	type Error = String;

	fn try_from(raw: RawConfig) -> Result<Self, Self::Error> {
		let mut tools = BTreeMap::new();
		for (key, value) in raw.tools {
			tools.insert(key.clone(), _tool_options(&key, value)?);
		}
		Ok(Self { tools })
	}
}

// the backend in the tool name picks the options table
fn _tool_options(key: &str, value: toml::Value) -> Result<ToolOptions, String> {
	let Some((backend, name)) = key.split_once(':') else {
		return Err(format!("missing backend in '{key}'"));
	};
	match backend {
		"core" => match name {
			// the distribution is parsed from the lane with the request
			"java" => {
				let options: JavaOptionsTable = match value {
					// shorthand form fills the same table
					toml::Value::String(version) => JavaOptionsTable { version, search_paths: None },
					table => table.try_into().map_err(|error| format!("invalid options for '{key}': {error}"))?,
				};
				Ok(ToolOptions::Java(options))
			}
			"node" => {
				let options: NodeOptionsTable = match value {
					// shorthand form fills the same table
					toml::Value::String(version) => NodeOptionsTable { version, search_paths: None },
					table => table.try_into().map_err(|error| format!("invalid options for '{key}': {error}"))?,
				};
				Ok(ToolOptions::Node(options))
			}
			// the variant is parsed from the key with the request
			name if name == "python" || name.starts_with("python+") => {
				let options: PythonOptionsTable = match value {
					// shorthand form fills the same table
					toml::Value::String(version) => PythonOptionsTable { version, search_paths: None },
					table => table.try_into().map_err(|error| format!("invalid options for '{key}': {error}"))?,
				};
				Ok(ToolOptions::Python(options))
			}
			_ => Err(format!("unsupported core tool '{name}' in '{key}'")),
		},
		"github" => {
			let mut options: GithubOptionsTable = match value {
				// shorthand form fills the same table
				toml::Value::String(version) => GithubOptionsTable {
					version,
					api_url: String::new(),
					search_paths: None,
					exposed: None,
					rename_shims: None,
				},
				table => table.try_into().map_err(|error| format!("invalid options for '{key}': {error}"))?,
			};
			// trim so the url can be concatenated with paths
			options.api_url = options.api_url.trim().trim_end_matches('/').to_owned();
			Ok(ToolOptions::Github(options))
		}
		_ => Err(format!("unsupported backend '{backend}' in '{key}'")),
	}
}

#[derive(Debug, PartialEq)]
pub(crate) enum ToolOptions {
	Github(GithubOptionsTable),
	Java(JavaOptionsTable),
	Node(NodeOptionsTable),
	Python(PythonOptionsTable),
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct GithubOptionsTable {
	pub(crate) version: String,
	#[serde(default)]
	pub(crate) api_url: String,
	#[serde(default)]
	pub(crate) search_paths: Option<Vec<String>>,
	#[serde(default)]
	pub(crate) exposed: Option<Vec<String>>,
	#[serde(default)]
	pub(crate) rename_shims: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct JavaOptionsTable {
	pub(crate) version: String,
	#[serde(default)]
	pub(crate) search_paths: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct NodeOptionsTable {
	pub(crate) version: String,
	#[serde(default)]
	pub(crate) search_paths: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct PythonOptionsTable {
	pub(crate) version: String,
	#[serde(default)]
	pub(crate) search_paths: Option<Vec<String>>,
}

#[derive(Debug)]
pub(crate) enum LoadError {
	Io { path: PathBuf, source: io::Error },
	Parse { path: PathBuf, source: toml::de::Error },
}

impl fmt::Display for LoadError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Io { path, source } => write!(f, "failed to read '{}': {source}", path.display()),
			Self::Parse { path, source } => write!(f, "failed to parse '{}': {source}", path.display()),
		}
	}
}

impl std::error::Error for LoadError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		match self {
			Self::Io { source, .. } => Some(source),
			Self::Parse { source, .. } => Some(source),
		}
	}
}

#[cfg(test)]
mod tests {
	use std::fs;
	use std::path::Path;

	use indoc::indoc;

	use super::*;

	fn _config(dir: &Path, name: &str, tools: &str) -> PathBuf {
		let path = dir.join(name);
		fs::write(&path, format!("[tools]\n{tools}\n")).unwrap();
		path
	}

	fn _version(options: &ToolOptions) -> &str {
		match options {
			ToolOptions::Github(table) => &table.version,
			ToolOptions::Java(table) => &table.version,
			ToolOptions::Node(table) => &table.version,
			ToolOptions::Python(table) => &table.version,
		}
	}

	#[test]
	fn loads_files_from_all_sources() {
		let tmp = tempfile::tempdir().unwrap();
		let project = _config(tmp.path(), "project.toml", r#""github:a/project" = "1""#);
		let system = _config(tmp.path(), "system.toml", r#""github:a/system" = "2""#);
		let registered = _config(tmp.path(), "registered.toml", r#""github:a/registered" = "3""#);
		let files = load(
			&ConfigPaths {
				system: vec![system.clone()],
				project: vec![project.clone()],
				..ConfigPaths::default()
			},
			std::slice::from_ref(&registered),
		)
		.unwrap();
		assert_eq!(files.len(), 3);
		assert_eq!(files[0].path, project);
		assert_eq!(files[1].path, system);
		assert_eq!(files[2].path, registered);
		assert_eq!(_version(&files[0].config.tools["github:a/project"]), "1");
		assert_eq!(_version(&files[1].config.tools["github:a/system"]), "2");
		assert_eq!(_version(&files[2].config.tools["github:a/registered"]), "3");
	}

	#[test]
	fn loads_string_form() {
		let tmp = tempfile::tempdir().unwrap();
		let tools = indoc! {r#"
		"github:owner/repo" = "latest"
		"core:java" = "temurin-21"
		"core:node" = "26"
		"core:python" = "3.13"
		"#};
		let path = _config(tmp.path(), "outpost.toml", tools);
		let files = load(
			&ConfigPaths {
				system: vec![path.clone()],
				project: vec![],
				..ConfigPaths::default()
			},
			&[],
		)
		.unwrap();
		assert_eq!(files.len(), 1);
		assert_eq!(files[0].path, path);
		assert_eq!(
			files[0].config.tools["github:owner/repo"],
			ToolOptions::Github(GithubOptionsTable {
				version: "latest".to_owned(),
				api_url: String::new(),
				search_paths: None,
				exposed: None,
				rename_shims: None,
			})
		);
		assert_eq!(
			files[0].config.tools["core:java"],
			ToolOptions::Java(JavaOptionsTable {
				version: "temurin-21".to_owned(),
				search_paths: None,
			})
		);
		assert_eq!(
			files[0].config.tools["core:node"],
			ToolOptions::Node(NodeOptionsTable {
				version: "26".to_owned(),
				search_paths: None,
			})
		);
		assert_eq!(
			files[0].config.tools["core:python"],
			ToolOptions::Python(PythonOptionsTable {
				version: "3.13".to_owned(),
				search_paths: None,
			})
		);
	}

	#[test]
	fn loads_table_form() {
		let tmp = tempfile::tempdir().unwrap();
		let tools = indoc! {r#"
		"github:owner/repo" = { version = "0.26.0" }
		"github:owner/other" = { version = "0.26.0", api_url = " http://127.0.0.1:8080/ " }
		"github:owner/empty" = { version = "0.26.0", exposed = [] }
		"github:owner/exposed" = { version = "0.26.0", exposed = ["tool", "bin/*"] }
		"github:owner/renamed" = { version = "0.26.0", rename_shims = { "tool_*" = "tool", "bin/helper" = "repo-helper" } }
		"core:java" = { version = "temurin-21", search_paths = ["home", "."] }
		"core:node" = { version = "26" }
		"core:python+freethreaded+debug" = { version = "3.14" }
		"#};
		let path = _config(tmp.path(), "outpost.toml", tools);
		let files = load(
			&ConfigPaths {
				system: vec![path],
				project: vec![],
				..ConfigPaths::default()
			},
			&[],
		)
		.unwrap();
		assert_eq!(
			files[0].config.tools["github:owner/repo"],
			ToolOptions::Github(GithubOptionsTable {
				version: "0.26.0".to_owned(),
				api_url: String::new(),
				search_paths: None,
				exposed: None,
				rename_shims: None,
			})
		);
		assert_eq!(
			files[0].config.tools["github:owner/other"],
			ToolOptions::Github(GithubOptionsTable {
				version: "0.26.0".to_owned(),
				api_url: "http://127.0.0.1:8080".to_owned(),
				search_paths: None,
				exposed: None,
				rename_shims: None,
			})
		);
		assert_eq!(
			files[0].config.tools["github:owner/empty"],
			ToolOptions::Github(GithubOptionsTable {
				version: "0.26.0".to_owned(),
				api_url: String::new(),
				search_paths: None,
				exposed: Some(Vec::new()),
				rename_shims: None,
			})
		);
		assert_eq!(
			files[0].config.tools["github:owner/exposed"],
			ToolOptions::Github(GithubOptionsTable {
				version: "0.26.0".to_owned(),
				api_url: String::new(),
				search_paths: None,
				exposed: Some(vec!["tool".to_owned(), "bin/*".to_owned()]),
				rename_shims: None,
			})
		);
		assert_eq!(
			files[0].config.tools["github:owner/renamed"],
			ToolOptions::Github(GithubOptionsTable {
				version: "0.26.0".to_owned(),
				api_url: String::new(),
				search_paths: None,
				exposed: None,
				rename_shims: Some(BTreeMap::from([
					("bin/helper".to_owned(), "repo-helper".to_owned()),
					("tool_*".to_owned(), "tool".to_owned())
				])),
			})
		);
		assert_eq!(
			files[0].config.tools["core:java"],
			ToolOptions::Java(JavaOptionsTable {
				version: "temurin-21".to_owned(),
				search_paths: Some(vec!["home".to_owned(), ".".to_owned()]),
			})
		);
		assert_eq!(
			files[0].config.tools["core:node"],
			ToolOptions::Node(NodeOptionsTable {
				version: "26".to_owned(),
				search_paths: None,
			})
		);
		assert_eq!(
			files[0].config.tools["core:python+freethreaded+debug"],
			ToolOptions::Python(PythonOptionsTable {
				version: "3.14".to_owned(),
				search_paths: None,
			})
		);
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
		#[rustfmt::skip]
		let cases = [
			(r#""github:owner/repo" = { version = "1", token = "x" }"#, "unknown field"),
			(r#""gitlab:owner/repo" = { version = "1" }"#, "unsupported backend 'gitlab'"),
			(r#""gitlab:owner/repo" = "1""#, "unsupported backend 'gitlab'"),
			(r#""owner/repo" = "1""#, "missing backend in 'owner/repo'"),
			(r#""core:python" = { version = "3.14", variant = "freethreaded" }"#, "unknown field"),
			(r#""core:ruby" = "1""#, "unsupported core tool 'ruby'"),
			(r#""core:node+freethreaded" = "26""#, "unsupported core tool 'node+freethreaded'"),
		];
		for (tools, needle) in cases {
			let tmp = tempfile::tempdir().unwrap();
			let path = _config(tmp.path(), "outpost.toml", tools);
			let error = load(
				&ConfigPaths {
					system: vec![path],
					project: vec![],
					..ConfigPaths::default()
				},
				&[],
			)
			.err()
			.unwrap();
			assert!(error.to_string().contains(needle), "{tools}: {error}");
		}
	}
}
