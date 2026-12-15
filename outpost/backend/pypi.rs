use std::collections::BTreeMap;
use std::env::consts::EXE_SUFFIX;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output};
use std::sync::Arc;
use std::{fmt, io};

use indoc::formatdoc;
use regex::regex;
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

use super::github::tag_component;
use crate::tools::lock::{LockTarget, LockedTool, PypiLock};
use crate::tools::tool_spec::PypiIdentity;
use crate::tools::version::Version;

#[derive(Clone, Copy)]
pub(crate) struct PypiBackend;

impl PypiBackend {
	pub(crate) async fn resolve(
		&self,
		identity: &PypiIdentity,
		uv_dir: Option<&Path>,
		python_dir: Option<&Path>,
		python_version: Option<&str>,
		env: &BTreeMap<String, String>,
	) -> Result<PypiLock, PypiError> {
		let identity = identity.clone();
		let uv_dir = uv_dir.ok_or(PypiError::MissingUv)?.to_path_buf();
		let python_dir = python_dir.ok_or(PypiError::MissingPython)?.to_path_buf();
		let python_version = python_version.ok_or(PypiError::MissingPython)?.to_owned();
		let env = env.clone();
		let task = tokio::task::spawn_blocking(move || _resolve(&identity, &uv_dir, &python_dir, &python_version, &env));
		task.await.unwrap_or_else(|error| Err(io::Error::other(error).into()))
	}

	#[allow(clippy::type_complexity)]
	pub(crate) async fn install_packages(
		&self,
		tools: &[(&LockedTool, Option<PathBuf>, Option<PathBuf>, &BTreeMap<String, String>)],
		target: LockTarget,
		semaphore: &Arc<Semaphore>,
		tools_dir: &Path,
	) -> Vec<Result<(), PypiError>> {
		let mut handles = Vec::with_capacity(tools.len());
		for (tool, uv_dir, python_dir, env) in tools {
			let LockedTool::Pypi(lock) = tool else {
				unreachable!("only pypi entries are installed with uv");
			};
			let permit = Arc::clone(semaphore).acquire_owned().await;
			let lock = lock.clone();
			let uv_dir = uv_dir.clone();
			let python_dir = python_dir.clone();
			let env = (*env).clone();
			let install_dir = tools_dir.join(tool.install_path(target));
			handles.push(tokio::task::spawn_blocking(move || match permit {
				Ok(_permit) => _install(&lock, uv_dir.as_deref(), python_dir.as_deref(), &env, &install_dir),
				Err(error) => Err(io::Error::other(error).into()),
			}));
		}
		// results keep spawn order so they zip with the tools
		let mut results = Vec::with_capacity(handles.len());
		for handle in handles {
			results.push(handle.await.unwrap_or_else(|error| Err(io::Error::other(error).into())));
		}
		results
	}
}

fn _resolve(identity: &PypiIdentity, uv_dir: &Path, python_dir: &Path, python_version: &str, env: &BTreeMap<String, String>) -> Result<PypiLock, PypiError> {
	let temp_dir = tempfile::tempdir()?;
	std::fs::write(temp_dir.path().join("requirements.in"), _requirement(identity))?;
	// uv also locks packages for newer python versions by default
	let project = formatdoc! {r#"
	[tool.uv]
	environments = ["python_version == '{python_version}'"]
	"#};
	std::fs::write(temp_dir.path().join("pyproject.toml"), project)?;
	let output = _run_uv("pip compile", uv_dir, env, temp_dir.path(), |uv| {
		uv.arg("requirements.in")
			.args(["--no-annotate", "--no-header", "--generate-hashes", "--no-build"])
			.arg("--universal") // the lock is shared with other platforms
			.arg("--python")
			.arg(_python(python_dir))
			.args(["--python-version", python_version])
	})?;
	let pypi_packages = _parse_requirements(&String::from_utf8_lossy(&output.stdout));
	let version = pypi_packages
		.keys()
		.find_map(|requirement| requirement.strip_prefix(&identity.name)?.strip_prefix("==")?.split(' ').next())
		.ok_or(PypiError::MissingVersion)?
		.to_owned();
	Ok(PypiLock {
		identity: identity.clone(),
		version,
		python_version: python_version.to_owned(),
		pypi_packages,
	})
}

// uv reads ==26 as 26.0.0, so a prefix needs the wildcard
fn _requirement(identity: &PypiIdentity) -> String {
	let name = &identity.name;
	match &identity.requested {
		Version::Latest => name.clone(),
		Version::Prefix(prefix) => format!("{name}=={prefix}.*"),
		// ranges such as >=24,<25 already have an operator
		Version::Exact(value) if value.starts_with(['<', '>', '!', '~']) => format!("{name}{value}"),
		Version::Exact(value) => format!("{name}=={value}"),
	}
}

// click==8.5.1 ; python_full_version < '3.15' \
//     --hash=sha256:8bb5376d... \
//     --hash=sha256:9bbfada7...
fn _parse_requirements(text: &str) -> BTreeMap<String, Vec<String>> {
	let mut pypi_packages: BTreeMap<String, Vec<String>> = BTreeMap::new();
	let mut hashes = &mut Vec::new();
	for line in text.lines() {
		let line = line.trim_end_matches('\\').trim();
		// other lines are options and comments that the user's uv config can add
		if line.starts_with(|first: char| first.is_ascii_alphanumeric()) {
			hashes = pypi_packages.entry(line.to_owned()).or_default();
		} else if let Some(hash) = line.strip_prefix("--hash=") {
			hashes.push(hash.to_owned());
		}
	}
	pypi_packages
}

fn _install(lock: &PypiLock, uv_dir: Option<&Path>, python_dir: Option<&Path>, env: &BTreeMap<String, String>, install_dir: &Path) -> Result<(), PypiError> {
	let uv_dir = uv_dir.ok_or(PypiError::MissingUv)?;
	let python_dir = python_dir.ok_or(PypiError::MissingPython)?;
	// an existing install_dir counts as installed, so it is only created by the rename at the end
	let temp_dir = install_dir.with_added_extension("tmp");
	if temp_dir.exists() {
		std::fs::remove_dir_all(&temp_dir)?;
	}
	std::fs::create_dir_all(&temp_dir)?;
	let mut requirements = String::new();
	for (requirement, hashes) in &lock.pypi_packages {
		requirements.push_str(requirement);
		for hash in hashes {
			requirements.push_str(" --hash=");
			requirements.push_str(hash);
		}
		requirements.push('\n');
	}
	std::fs::write(temp_dir.join("requirements.txt"), requirements)?;
	let result = _run_uv("venv", uv_dir, env, &temp_dir, |uv| {
		uv.arg(".")
			.arg("--allow-existing") // the folder already has requirements.txt
			.arg("--relocatable") // the folder is renamed below
			.arg("--python")
			.arg(_python(python_dir))
	})
	.and_then(|_| {
		_run_uv("pip sync", uv_dir, env, &temp_dir, |uv| {
			uv.arg("requirements.txt").args(["--require-hashes", "--no-build", "--python", "."])
		})
	});
	if let Err(error) = result {
		let _ = std::fs::remove_dir_all(&temp_dir);
		return Err(error);
	}
	std::fs::rename(&temp_dir, install_dir)?;
	Ok(())
}

fn _run_uv(
	command: &'static str,
	uv_dir: &Path,
	env: &BTreeMap<String, String>,
	current_dir: &Path,
	configure: impl FnOnce(&mut Command) -> &mut Command,
) -> Result<Output, PypiError> {
	let path = uv_dir.join(format!("uv{EXE_SUFFIX}"));
	if !path.is_file() {
		return Err(PypiError::MissingUvExecutable(path));
	}
	let mut uv = Command::new(path);
	uv.args(command.split(' ')).envs(env).current_dir(current_dir);
	let output = configure(&mut uv).output()?;
	if !output.status.success() {
		return Err(PypiError::Uv {
			command,
			status: output.status,
			stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
		});
	}
	Ok(output)
}

fn _python(python_dir: &Path) -> PathBuf {
	python_dir.join(if cfg!(windows) { "python.exe" } else { "bin/python3" })
}

// dependencies and python can differ at the same version so the folder name includes a hash
pub(crate) fn install_path(lock: &PypiLock) -> PathBuf {
	let name = lock.identity.name.replace('-', "_");
	let content = serde_json::to_vec(&(&lock.python_version, &lock.pypi_packages)).expect("pypi packages have string keys");
	let digest = Sha256::digest(content);
	let hash: String = digest.iter().take(4).map(|byte| format!("{byte:02x}")).collect();
	PathBuf::from(format!("pypi_{name}")).join(format!("{}_{hash}", tag_component(&lock.version)))
}

pub(crate) fn search_paths() -> Vec<PathBuf> {
	vec![PathBuf::from(if cfg!(windows) { "Scripts" } else { "bin" })]
}

// the folder in search_paths also has python and the binaries of dependencies
pub(crate) fn tool_binaries(lock: &PypiLock, install_dir: &Path) -> io::Result<Vec<PathBuf>> {
	let lib_dir = if cfg!(windows) {
		install_dir.join("Lib")
	} else {
		install_dir.join("lib").join(format!("python{}", lock.python_version))
	};
	let mut binaries = Vec::new();
	for entry in std::fs::read_dir(lib_dir.join("site-packages"))? {
		let entry = entry?;
		// find the tool's own info folder, such as black-26.12.0.dist-info
		let file_name = entry.file_name();
		let name = file_name.to_str().and_then(|name| name.strip_suffix(".dist-info")?.split('-').next());
		if name.is_none_or(|name| normalize_name(name) != lock.identity.name) {
			continue;
		}
		let record = std::fs::read_to_string(entry.path().join("RECORD"))?;
		for line in record.lines() {
			// ../../Scripts/black.exe,sha256=0b9k4oFR...,47104
			if let Some((path, _)) = line.strip_prefix("../").and_then(|line| line.split_once(',')) {
				binaries.push(PathBuf::from(path.trim_start_matches("../")));
			}
		}
	}
	Ok(binaries)
}

// pypi treats foo-bar, foo_bar and Foo.Bar as the same package
pub(crate) fn normalize_name(name: &str) -> String {
	regex!(r"[._-]+").replace_all(name, "-").to_ascii_lowercase()
}

#[derive(Debug)]
pub(crate) enum PypiError {
	Io(io::Error),
	MissingUv,
	MissingPython,
	MissingUvExecutable(PathBuf),
	MissingVersion,
	Uv {
		command: &'static str,
		status: ExitStatus,
		stderr: String,
	},
}

impl From<io::Error> for PypiError {
	fn from(error: io::Error) -> Self {
		Self::Io(error)
	}
}

impl fmt::Display for PypiError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Io(error) => write!(f, "pypi io failed:\n{error}"),
			Self::MissingUv => write!(f, "pypi tools need uv, add 'github:astral-sh/uv' to the config"),
			Self::MissingPython => write!(f, "pypi tools need python, add 'core:python' to the config"),
			Self::MissingUvExecutable(path) => write!(f, "uv not found at '{}'", path.display()),
			Self::MissingVersion => write!(f, "uv output has no version for this package"),
			Self::Uv { command, status, stderr } if stderr.is_empty() => write!(f, "uv {command} failed with {status}"),
			Self::Uv { command, status, stderr } => write!(f, "uv {command} failed with {status}:\n{stderr}"),
		}
	}
}

impl std::error::Error for PypiError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		match self {
			Self::Io(error) => Some(error),
			Self::MissingUv => None,
			Self::MissingPython => None,
			Self::MissingUvExecutable(_) => None,
			Self::MissingVersion => None,
			Self::Uv { .. } => None,
		}
	}
}

#[cfg(test)]
mod tests {
	use indoc::indoc;

	use super::*;

	#[test]
	fn translates_versions_to_requirements() {
		for (input, expected) in [
			("latest", "tool"),
			("26", "tool==26.*"),
			("26.12.0", "tool==26.12.0.*"),
			("=26.12.0", "tool==26.12.0"),
			("26.*", "tool==26.*"),
			("26.12.0b1", "tool==26.12.0b1"),
			(">=24,<25", "tool>=24,<25"),
			("~=24.1", "tool~=24.1"),
		] {
			let identity = PypiIdentity {
				name: "tool".to_owned(),
				requested: Version::parse(input),
			};
			assert_eq!(_requirement(&identity), expected, "{input}");
		}
	}

	#[test]
	fn parses_requirements_with_hashes() {
		let text = indoc! {r#"
		--index-url https://pypi.org/simple

		colorama==0.4.6 ; python_full_version < '3.15' and sys_platform == 'win32' \
			--hash=sha256:08695f5c \
			--hash=sha256:4f1d9991
			# from https://pypi.org/simple
		tqdm==4.70.1 ; python_full_version < '3.15' \
			--hash=sha256:c293e525 \
			--hash=sha256:cefd0eca
			# from https://pypi.org/simple
		"#};
		let colorama = "colorama==0.4.6 ; python_full_version < '3.15' and sys_platform == 'win32'";
		let tqdm = "tqdm==4.70.1 ; python_full_version < '3.15'";
		let expected = BTreeMap::from([
			(colorama.to_owned(), vec!["sha256:08695f5c".to_owned(), "sha256:4f1d9991".to_owned()]),
			(tqdm.to_owned(), vec!["sha256:c293e525".to_owned(), "sha256:cefd0eca".to_owned()]),
		]);
		assert_eq!(_parse_requirements(text), expected);
	}
}
