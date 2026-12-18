use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::backend::rust;
use crate::config::toml::to_toml_string;
use crate::tools::tool_spec::{AquaIdentity, GithubIdentity, Identity, JavaIdentity, NodeIdentity, NpmIdentity, PypiIdentity, PythonIdentity, RustIdentity};

pub(crate) const VERSION: u32 = 1;

pub(crate) fn read(data_dir: &Path) -> Result<(State, Option<String>), StateError> {
	let path = data_dir.join("state.toml");
	match std::fs::read_to_string(&path) {
		Ok(text) if text.trim().is_empty() => Ok((State::default(), Some(text))),
		Ok(text) => {
			let state = toml::from_str::<State>(&text).map_err(|source| (path.clone(), source))?;
			Ok((state, Some(text)))
		}
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok((State::default(), None)),
		Err(source) => Err((path, source).into()),
	}
}

pub(crate) fn write(data_dir: &Path, state: &State, text: Option<&str>) -> Result<(), StateError> {
	let serialized = to_toml_string(state)?;
	if text == Some(serialized.as_str()) {
		return Ok(());
	}
	let path = data_dir.join("state.toml");
	let temp = path.with_extension("toml.tmp");
	std::fs::write(&temp, serialized).map_err(|source| (temp.clone(), source))?;
	std::fs::rename(&temp, &path).map_err(|source| (path.clone(), source))?;
	Ok(())
}

pub(crate) fn register_config(state: &mut State, system_configs: &[PathBuf], project_configs: &[PathBuf]) {
	// registered paths are written canonical
	let mut registered: Vec<_> = std::mem::take(&mut state.registered_paths)
		.into_iter()
		.chain(project_configs.iter().cloned())
		.filter(|path| !system_configs.contains(path))
		.collect();
	registered.sort();
	registered.dedup();
	state.registered_paths = registered;
}

#[derive(Deserialize, Serialize)]
pub(crate) struct State {
	pub(crate) version: u32,
	#[serde(default)]
	pub(crate) registered_paths: Vec<PathBuf>,
	// indexed binaries and the config inputs that found them, keyed by install path
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub(crate) binaries: BTreeMap<PathBuf, IndexedBinaries>,
	// shim name -> one entry per installed version with its identity, install path, and binary
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub(crate) shims: BTreeMap<String, Vec<ShimEntry>>,
}

impl Default for State {
	fn default() -> Self {
		Self {
			version: VERSION,
			registered_paths: Vec::new(),
			binaries: BTreeMap::new(),
			shims: BTreeMap::new(),
		}
	}
}

#[derive(Debug, Default, Deserialize, PartialEq, Serialize)]
pub(crate) struct IndexedBinaries {
	pub(crate) search_paths: Vec<PathBuf>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub(crate) expose: Option<Vec<String>>,
	pub(crate) binaries: Vec<PathBuf>,
}

impl IndexedBinaries {
	pub(crate) fn new<T>(search_paths: &[&Path], expose: Option<&[(T, &str)]>) -> Self {
		// sort search paths and exposed patterns so their order does not matter
		let mut search_paths: Vec<PathBuf> = search_paths.iter().map(|search_path| search_path.to_path_buf()).collect();
		search_paths.sort();
		search_paths.dedup();
		let expose = expose.map(|patterns| {
			let mut expose: Vec<String> = patterns.iter().map(|(_, pattern)| (*pattern).to_owned()).collect();
			expose.sort();
			expose.dedup();
			expose
		});
		Self {
			search_paths,
			expose,
			binaries: Vec::new(),
		}
	}
}

#[derive(Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "backend", rename_all = "lowercase")]
pub(crate) enum ShimEntry {
	Aqua(AquaShim),
	Github(GithubShim),
	Java(JavaShim),
	Node(NodeShim),
	Npm(NpmShim),
	Python(PythonShim),
	Pypi(PypiShim),
	Rust(RustShim),
}

impl ShimEntry {
	pub(crate) fn identity(&self) -> Identity {
		match self {
			Self::Aqua(shim) => Identity::Aqua(shim.identity.clone()),
			Self::Github(shim) => Identity::Github(shim.identity.clone()),
			Self::Java(shim) => Identity::Java(shim.identity.clone()),
			Self::Node(shim) => Identity::Node(shim.identity.clone()),
			Self::Npm(shim) => Identity::Npm(shim.identity.clone()),
			Self::Python(shim) => Identity::Python(shim.identity.clone()),
			Self::Pypi(shim) => Identity::Pypi(shim.identity.clone()),
			Self::Rust(shim) => Identity::Rust(shim.identity.clone()),
		}
	}

	pub(crate) fn install_path(&self) -> &Path {
		match self {
			Self::Aqua(shim) => &shim.install_path,
			Self::Github(shim) => &shim.install_path,
			Self::Java(shim) => &shim.install_path,
			Self::Node(shim) => &shim.install_path,
			Self::Npm(shim) => &shim.install_path,
			Self::Python(shim) => &shim.install_path,
			Self::Pypi(shim) => &shim.install_path,
			Self::Rust(shim) => &shim.install_path,
		}
	}

	pub(crate) fn binary(&self) -> &Path {
		match self {
			Self::Aqua(shim) => &shim.binary,
			Self::Github(shim) => &shim.binary,
			Self::Java(shim) => &shim.binary,
			Self::Node(shim) => &shim.binary,
			Self::Npm(shim) => &shim.binary,
			Self::Python(shim) => &shim.binary,
			Self::Pypi(shim) => &shim.binary,
			Self::Rust(shim) => &shim.binary,
		}
	}

	pub(crate) fn backend_env(&self, install_dir: &Path) -> BTreeMap<String, String> {
		match self {
			Self::Aqua(_) | Self::Github(_) | Self::Java(_) | Self::Node(_) | Self::Npm(_) | Self::Python(_) | Self::Pypi(_) => BTreeMap::new(),
			Self::Rust(shim) => rust::env(install_dir, &shim.version),
		}
	}
}

#[derive(Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct AquaShim {
	#[serde(flatten)]
	pub(crate) identity: AquaIdentity,
	pub(crate) install_path: PathBuf,
	pub(crate) binary: PathBuf,
}

#[derive(Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct GithubShim {
	#[serde(flatten)]
	pub(crate) identity: GithubIdentity,
	pub(crate) install_path: PathBuf,
	pub(crate) binary: PathBuf,
}

#[derive(Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct JavaShim {
	#[serde(flatten)]
	pub(crate) identity: JavaIdentity,
	pub(crate) install_path: PathBuf,
	pub(crate) binary: PathBuf,
}

#[derive(Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct NodeShim {
	#[serde(flatten)]
	pub(crate) identity: NodeIdentity,
	pub(crate) install_path: PathBuf,
	pub(crate) binary: PathBuf,
}

#[derive(Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct NpmShim {
	#[serde(flatten)]
	pub(crate) identity: NpmIdentity,
	pub(crate) install_path: PathBuf,
	pub(crate) binary: PathBuf,
}

#[derive(Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct PythonShim {
	#[serde(flatten)]
	pub(crate) identity: PythonIdentity,
	pub(crate) install_path: PathBuf,
	pub(crate) binary: PathBuf,
}

#[derive(Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct PypiShim {
	#[serde(flatten)]
	pub(crate) identity: PypiIdentity,
	pub(crate) install_path: PathBuf,
	pub(crate) binary: PathBuf,
}

#[derive(Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct RustShim {
	#[serde(flatten)]
	pub(crate) identity: RustIdentity,
	pub(crate) version: String, // needed because all versions share the same install path
	pub(crate) install_path: PathBuf,
	pub(crate) binary: PathBuf,
}

#[derive(Debug)]
pub(crate) enum StateError {
	Io { path: PathBuf, source: std::io::Error },
	Parse { path: PathBuf, source: toml::de::Error },
	Serialize(toml_edit::ser::Error),
}

impl From<(PathBuf, std::io::Error)> for StateError {
	fn from((path, source): (PathBuf, std::io::Error)) -> Self {
		Self::Io { path, source }
	}
}

impl From<(PathBuf, toml::de::Error)> for StateError {
	fn from((path, source): (PathBuf, toml::de::Error)) -> Self {
		Self::Parse { path, source }
	}
}

impl From<toml_edit::ser::Error> for StateError {
	fn from(source: toml_edit::ser::Error) -> Self {
		Self::Serialize(source)
	}
}

impl fmt::Display for StateError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Io { path, source } => write!(f, "failed to access '{}':\n{source}", path.display()),
			Self::Parse { path, source } => write!(f, "failed to parse state '{}':\n{source}", path.display()),
			Self::Serialize(error) => write!(f, "failed to serialize state:\n{error}"),
		}
	}
}

impl std::error::Error for StateError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		match self {
			Self::Io { source, .. } => Some(source),
			Self::Parse { source, .. } => Some(source),
			Self::Serialize(error) => Some(error),
		}
	}
}

#[cfg(test)]
mod tests {
	use std::collections::BTreeMap;
	use std::path::PathBuf;

	use super::*;
	use crate::backend::_fixtures::gh_identity;

	#[test]
	fn round_trips_binaries_and_shims() {
		let dir = tempfile::tempdir().unwrap();
		let state = State {
			version: VERSION,
			registered_paths: vec![PathBuf::from("project/outpost.toml")],
			binaries: BTreeMap::from([(PathBuf::from("github_owner_repo/1.2.3"), IndexedBinaries {
				search_paths: vec![PathBuf::from("")],
				expose: Some(vec!["rg".to_owned()]),
				binaries: vec![PathBuf::from("rg"), PathBuf::from("doc/rg")],
			})]),
			shims: BTreeMap::from([("rg".to_owned(), vec![ShimEntry::Github(GithubShim {
				identity: gh_identity("owner/repo", "1.2.3"),
				install_path: PathBuf::from("github_owner_repo/1.2.3"),
				binary: PathBuf::from("rg"),
			})])]),
		};
		write(dir.path(), &state, None).unwrap();
		let (read, _) = read(dir.path()).unwrap();
		assert_eq!(read.registered_paths, state.registered_paths);
		assert_eq!(read.binaries, state.binaries);
		assert_eq!(read.shims, state.shims);
	}

	#[test]
	fn omits_empty_indexes() {
		let dir = tempfile::tempdir().unwrap();
		write(dir.path(), &State::default(), None).unwrap();
		let text = std::fs::read_to_string(dir.path().join("state.toml")).unwrap();
		assert!(!text.contains("binaries"));
		assert!(!text.contains("shims"));
	}

	#[test]
	fn registers_only_project_configs() {
		let project = PathBuf::from("project/outpost.toml");
		let system = PathBuf::from("system/outpost.toml");
		let mut state = State::default();
		register_config(&mut state, std::slice::from_ref(&system), &[system.clone(), project.clone()]);
		assert_eq!(state.registered_paths.as_slice(), std::slice::from_ref(&project));
		// registering the same project again does not duplicate it
		register_config(&mut state, std::slice::from_ref(&system), std::slice::from_ref(&project));
		assert_eq!(state.registered_paths, vec![project]);
	}

	#[test]
	fn reads_state_without_indexes() {
		let dir = tempfile::tempdir().unwrap();
		std::fs::write(dir.path().join("state.toml"), "version = 1\nregistered_paths = [\"project/outpost.toml\"]\n").unwrap();
		let (state, _) = read(dir.path()).unwrap();
		assert_eq!(state.version, VERSION);
		assert_eq!(state.registered_paths, vec![PathBuf::from("project/outpost.toml")]);
		assert!(state.binaries.is_empty());
		assert!(state.shims.is_empty());
	}

	#[test]
	fn rejects_invalid_state() {
		let dir = tempfile::tempdir().unwrap();
		std::fs::write(dir.path().join("state.toml"), "[registered_paths\n").unwrap();
		assert!(matches!(read(dir.path()), Err(StateError::Parse { .. })));
	}
}
