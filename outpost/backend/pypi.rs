use std::collections::BTreeMap;
use std::env::consts::EXE_SUFFIX;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output, Stdio};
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
		progress: PypiProgressFn,
	) -> Vec<Result<(), PypiError>> {
		let mut handles = Vec::with_capacity(tools.len());
		for (index, (tool, uv_dir, python_dir, env)) in tools.iter().enumerate() {
			let LockedTool::Pypi(lock) = tool else {
				unreachable!("only pypi entries are installed with uv");
			};
			let permit = Arc::clone(semaphore).acquire_owned().await;
			let lock = lock.clone();
			let uv_dir = uv_dir.clone();
			let python_dir = python_dir.clone();
			let env = (*env).clone();
			let install_dir = tools_dir.join(tool.install_path(target));
			let progress = Arc::clone(&progress);
			handles.push(tokio::task::spawn_blocking(move || {
				let result = match permit {
					Ok(_permit) => _install(&lock, uv_dir.as_deref(), python_dir.as_deref(), &env, &install_dir, index, &progress),
					Err(error) => Err(io::Error::other(error).into()),
				};
				progress(PypiProgress {
					index,
					stage: PypiStage::Install,
					downloads: Vec::new(),
					done: 0,
					finished: true,
				});
				result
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
	let output = _run_uv(uv_dir, env, temp_dir.path(), |uv| {
		uv.args(["pip", "compile", "requirements.in"])
			.args(["--no-annotate", "--no-header", "--generate-hashes"])
			.args(_build_only_git(identity))
			.arg("--universal") // the lock is shared with other platforms
			.arg("--default-index")
			.arg(_default_index(identity))
			.arg("--python")
			.arg(_python(python_dir))
			.args(["--python-version", python_version])
	})?;
	let pypi_packages = _parse_requirements(&String::from_utf8_lossy(&output.stdout));
	let version = _locked_version(&identity.name, &pypi_packages)?;
	Ok(PypiLock {
		identity: identity.clone(),
		version,
		python_version: python_version.to_owned(),
		pypi_packages,
	})
}

// uv reads ==26 as 26.0.0, so a prefix needs the wildcard
fn _requirement(identity: &PypiIdentity) -> String {
	let name = match identity.extras.as_slice() {
		[] => identity.name.clone(),
		extras => format!("{}[{}]", identity.name, extras.join(",")),
	};
	match (&identity.git, &identity.requested) {
		(Some(url), _) if url.scheme().starts_with("git") => format!("{name} @ {url}"),
		// uv reads a plain https url as an archive
		(Some(url), _) => format!("{name} @ git+{url}"),
		(None, Version::Latest) => name.clone(),
		(None, Version::Prefix(prefix)) => format!("{name}=={prefix}.*"),
		(None, Version::Exact(value)) => format!("{name}=={value}"),
		// the space keeps a bare value from joining the name into another package, as in toolnext
		(None, Version::Native(value)) => format!("{name} {value}"),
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

// a git line has no version, so its commit stands in
fn _locked_version(name: &str, pypi_packages: &BTreeMap<String, Vec<String>>) -> Result<String, PypiError> {
	pypi_packages
		.keys()
		.find_map(|requirement| regex!(r"^==(?<version>\S+)|^ @ \S+@(?<commit>[0-9a-f]{7})").captures(requirement.strip_prefix(name)?))
		.and_then(|captures| captures.name("version").or(captures.name("commit")))
		.map(|value| value.as_str().to_owned())
		.ok_or(PypiError::MissingVersion)
}

fn _install(
	lock: &PypiLock,
	uv_dir: Option<&Path>,
	python_dir: Option<&Path>,
	env: &BTreeMap<String, String>,
	install_dir: &Path,
	index: usize,
	progress: &PypiProgressFn,
) -> Result<(), PypiError> {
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
	let mut state = PypiProgress {
		index,
		stage: PypiStage::Download,
		downloads: Vec::new(),
		done: 0,
		finished: false,
	};
	progress(state.clone());
	let result = _run_uv(uv_dir, env, &temp_dir, |uv| {
		uv.args(["venv", "."])
			.arg("--allow-existing") // the folder already has requirements.txt
			.arg("--relocatable") // the folder is renamed below
			.arg("--python")
			.arg(_python(python_dir))
	})
	.and_then(|_| {
		_run_pip_sync(uv_dir, env, &temp_dir, &lock.identity, |line| {
			if _parse_uv_line(&mut state, line) {
				progress(state.clone());
			}
		})
	});
	if let Err(error) = result {
		let _ = std::fs::remove_dir_all(&temp_dir);
		return Err(error);
	}
	std::fs::rename(&temp_dir, install_dir)?;
	Ok(())
}

fn _run_pip_sync(
	uv_dir: &Path,
	env: &BTreeMap<String, String>,
	current_dir: &Path,
	identity: &PypiIdentity,
	mut on_line: impl FnMut(&str),
) -> Result<(), PypiError> {
	let mut uv = _uv(uv_dir, env, current_dir)?;
	uv.args(["pip", "sync", "requirements.txt"])
		// a git line has no hash, its commit pins it and the other lines are still checked
		.arg(if identity.git.is_some() { "--verify-hashes" } else { "--require-hashes" })
		.args(_build_only_git(identity))
		.args(["--default-index", _default_index(identity).as_str()])
		.args(["--python", "."])
		.args(["--color", "never"]); // overrides FORCE_COLOR, colored lines cannot be parsed
	let mut child = uv.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn()?;
	let mut stderr = String::new();
	let read = child.stderr.take().map_or(Ok(()), |pipe| {
		for line in BufReader::new(pipe).split(b'\n') {
			let line = line?;
			let line = String::from_utf8_lossy(&line);
			on_line(&line);
			stderr.push_str(&line);
			stderr.push('\n');
		}
		Ok::<_, io::Error>(())
	});
	// wait for uv to exit even when reading failed
	let status = child.wait()?;
	read?;
	if !status.success() {
		return Err(PypiError::Uv {
			status,
			stderr: stderr.trim().to_owned(),
		});
	}
	Ok(())
}

fn _parse_uv_line(state: &mut PypiProgress, line: &str) -> bool {
	let line = line.trim();
	// the size is missing when uv does not know it
	if let Some(captures) = regex!(r"^Downloading (?<name>\S+)(?: \((?<value>[\d.]+)(?<unit>\w+)\))?$").captures(line) {
		let size = captures.name("value").map_or(0, |value| _parse_size(value.as_str(), &captures["unit"]));
		state.downloads.push((captures["name"].to_owned(), size));
	} else if let Some(name) = line.strip_prefix("Downloaded ") {
		let Some(position) = state.downloads.iter().position(|(download, _)| download == name) else {
			return false;
		};
		let (_, size) = state.downloads.remove(position);
		state.done += size;
	// a git checkout and build have no size
	} else if let Some(captures) = regex!(r"^(?<verb>Updating|Updated|Building|Built) (?:\S*/(?<repo>[^/\s]+?)(?:\.git)? \(|(?<tool>\S+) @ )").captures(line) {
		let name = captures.name("repo").or(captures.name("tool")).map_or("", |name| name.as_str());
		match &captures["verb"] {
			"Updating" | "Building" => state.downloads.push((name.to_owned(), 0)),
			_ => state.downloads.retain(|(download, _)| download != name),
		}
	} else if line.starts_with("Prepared ") {
		state.stage = PypiStage::Install;
		state.downloads.clear();
		state.done = 0;
	} else {
		return false;
	}
	true
}

fn _parse_size(value: &str, unit: &str) -> u64 {
	let scale: u64 = match unit {
		"B" => 1,
		"KiB" => 1 << 10,
		"MiB" => 1 << 20,
		"GiB" => 1 << 30,
		"TiB" => 1 << 40,
		_ => 0,
	};
	(value.parse::<f64>().unwrap_or(0.0) * scale as f64) as u64
}

fn _run_uv(
	uv_dir: &Path,
	env: &BTreeMap<String, String>,
	current_dir: &Path,
	configure: impl FnOnce(&mut Command) -> &mut Command,
) -> Result<Output, PypiError> {
	let mut uv = _uv(uv_dir, env, current_dir)?;
	let output = configure(&mut uv).output()?;
	if !output.status.success() {
		return Err(PypiError::Uv {
			status: output.status,
			stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
		});
	}
	Ok(output)
}

fn _uv(uv_dir: &Path, env: &BTreeMap<String, String>, current_dir: &Path) -> Result<Command, PypiError> {
	let path = uv_dir.join(format!("uv{EXE_SUFFIX}"));
	if !path.is_file() {
		return Err(PypiError::MissingUvExecutable(path));
	}
	let mut uv = Command::new(path);
	uv.envs(env).current_dir(current_dir);
	Ok(uv)
}

// only a git tool is built, uv rejects --no-build next to --no-binary so :all: stands in
fn _build_only_git(identity: &PypiIdentity) -> Vec<&str> {
	let mut args = vec!["--only-binary", ":all:"];
	if identity.git.is_some() {
		args.extend(["--no-binary", identity.name.as_str()]);
	}
	args
}

// always passed so the locked index wins and its name lets uv read UV_INDEX_OUTPOST_* credentials
fn _default_index(identity: &PypiIdentity) -> String {
	match &identity.index {
		Some(url) => format!("outpost={url}"),
		None => "https://pypi.org/simple".to_owned(), // unnamed so mirror credentials never reach pypi.org
	}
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
pub(crate) fn tool_binaries(lock: &PypiLock, install_dir: &Path, expose: &[&str]) -> io::Result<Vec<(String, PathBuf)>> {
	let lib_dir = if cfg!(windows) {
		install_dir.join("Lib")
	} else {
		install_dir.join("lib").join(format!("python{}", lock.python_version))
	};
	let mut binaries = Vec::new();
	for entry in std::fs::read_dir(lib_dir.join("site-packages"))? {
		let entry = entry?;
		// find the info folders of the tool and the exposed packages, such as black-26.12.0.dist-info
		let file_name = entry.file_name();
		let Some(name) = file_name.to_str().and_then(|name| name.strip_suffix(".dist-info")?.split('-').next()) else {
			continue;
		};
		let name = normalize_name(name);
		if name != lock.identity.name && !expose.contains(&name.as_str()) {
			continue;
		}
		let record = std::fs::read_to_string(entry.path().join("RECORD"))?;
		for line in record.lines() {
			// ../../Scripts/black.exe,sha256=0b9k4oFR...,47104
			if let Some((path, _)) = line.strip_prefix("../").and_then(|line| line.split_once(',')) {
				binaries.push((name.clone(), PathBuf::from(path.trim_start_matches("../"))));
			}
		}
	}
	Ok(binaries)
}

// package and extra names share these rules
pub(crate) fn is_valid_name(name: &str) -> bool {
	regex!(r"^[a-zA-Z0-9](?:[a-zA-Z0-9-._]*[a-zA-Z0-9])?$").is_match(name)
}

// pypi treats foo-bar, foo_bar and Foo.Bar as the same package
pub(crate) fn normalize_name(name: &str) -> String {
	regex!(r"[._-]+").replace_all(name, "-").to_ascii_lowercase()
}

pub(crate) type PypiProgressFn = Arc<dyn Fn(PypiProgress) + Send + Sync>;

#[derive(Clone)]
pub(crate) struct PypiProgress {
	pub(crate) index: usize,
	pub(crate) stage: PypiStage,
	pub(crate) downloads: Vec<(String, u64)>,
	pub(crate) done: u64,
	pub(crate) finished: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PypiStage {
	Download,
	Install,
}

#[derive(Debug)]
pub(crate) enum PypiError {
	Io(io::Error),
	MissingUv,
	MissingPython,
	MissingUvExecutable(PathBuf),
	MissingVersion,
	Uv { status: ExitStatus, stderr: String },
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
			Self::Uv { status, stderr } if stderr.is_empty() => write!(f, "uv failed with {status}"),
			Self::Uv { status, stderr } => write!(f, "uv failed with {status}:\n{stderr}"),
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
	use reqwest::Url;

	use super::*;

	#[test]
	fn translates_git_urls_to_requirements() {
		#[rustfmt::skip]
		let cases = [
			("https://github.com/o/r@v1", "tool @ git+https://github.com/o/r@v1"),
			("git+ssh://git@github.com/o/r@v1#subdirectory=cli", "tool @ git+ssh://git@github.com/o/r@v1#subdirectory=cli"),
		];
		for (git, expected) in cases {
			let identity = PypiIdentity {
				git: Some(Url::parse(git).unwrap()),
				index: None,
				name: "tool".to_owned(),
				extras: Vec::new(),
				requested: Version::Latest,
			};
			assert_eq!(_requirement(&identity), expected, "{git}");
		}
	}

	#[test]
	fn translates_versions_to_requirements() {
		for (input, expected) in [
			("latest", "tool"),
			("26", "tool==26.*"),
			("26.12.0", "tool==26.12.0.*"),
			("=26.12.0", "tool==26.12.0"),
			("=26.12.0b1", "tool==26.12.0b1"),
			("==26.*", "tool ==26.*"),
			("==26.12.0", "tool ==26.12.0"),
			(">=24,<25", "tool >=24,<25"),
			("~=24.1", "tool ~=24.1"),
			("!=26.1", "tool !=26.1"),
			("next", "tool next"),
		] {
			let identity = PypiIdentity {
				git: None,
				index: None,
				name: "tool".to_owned(),
				extras: Vec::new(),
				requested: Version::parse_native(input),
			};
			assert_eq!(_requirement(&identity), expected, "{input}");
		}
		let identity = PypiIdentity {
			git: None,
			index: None,
			name: "tool".to_owned(),
			extras: vec!["a".to_owned(), "b".to_owned()],
			requested: Version::parse("26"),
		};
		assert_eq!(_requirement(&identity), "tool[a,b]==26.*");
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

	#[test]
	fn reads_locked_versions() {
		let dependency = "peppercorn==0.6 ; python_full_version < '3.15'";
		#[rustfmt::skip]
		let cases = [
			("tool @ git+https://github.com/o/r@621e4974ca25ce531773def586ba3ed8e736b3fc ; python_full_version < '3.15'", Some("621e497")),
			("tool @ git+https://github.com/o/r@621e4974ca25ce531773def586ba3ed8e736b3fc#subdirectory=cli", Some("621e497")),
			("tool @ git+ssh://git@github.com/o/r@621e4974ca25ce531773def586ba3ed8e736b3fc", Some("621e497")),
			("tool==26.12.0 ; python_full_version < '3.15'", Some("26.12.0")),
			("toolnext==1.0", None),
		];
		for (requirement, expected) in cases {
			let pypi_packages = BTreeMap::from([(dependency.to_owned(), Vec::new()), (requirement.to_owned(), Vec::new())]);
			assert_eq!(_locked_version("tool", &pypi_packages).ok().as_deref(), expected, "{requirement}");
		}
	}

	#[test]
	fn parses_uv_progress_lines() {
		const MIB: f64 = (1 << 20) as f64;
		let mut state = PypiProgress {
			index: 0,
			stage: PypiStage::Download,
			downloads: Vec::new(),
			done: 0,
			finished: false,
		};
		let output = indoc! {r#"
		Using Python 3.12.16 environment at: .
		Resolved 9 packages in 12ms
		Downloading black (1.5MiB)
		Downloading ruff (10.0MiB)
		Downloading numpy (12.0MiB)
		 Downloaded black
		 Downloaded ruff
		 Downloaded numpy
		Prepared 9 packages in 1.44s
		Installed 9 packages in 1.09s
		 + black==26.12.0
		 + click==8.5.1
		 + mypy-extensions==1.2.0
		 + numpy==2.5.5
		 + packaging==26.4
		 + pathspec==1.1.1
		 + platformdirs==4.15.0
		 + pytokens==0.4.1
		 + ruff==0.17.7
		"#};
		let mut updates = Vec::new();
		for line in output.lines() {
			if _parse_uv_line(&mut state, line) {
				let names: Vec<_> = state.downloads.iter().map(|(name, _)| name.as_str()).collect();
				updates.push((state.stage, names.join(", "), state.done as f64 / MIB));
			}
		}
		let expected = [
			(PypiStage::Download, "black", 0.0),
			(PypiStage::Download, "black, ruff", 0.0),
			(PypiStage::Download, "black, ruff, numpy", 0.0),
			(PypiStage::Download, "ruff, numpy", 1.5),
			(PypiStage::Download, "numpy", 11.5),
			(PypiStage::Download, "", 23.5),
			(PypiStage::Install, "", 0.0),
		];
		assert_eq!(updates, expected.map(|(stage, names, done)| (stage, names.to_owned(), done)));
	}

	#[test]
	fn parses_uv_git_progress_lines() {
		let mut state = PypiProgress {
			index: 0,
			stage: PypiStage::Download,
			downloads: Vec::new(),
			done: 0,
			finished: false,
		};
		let output = indoc! {r#"
		Using Python 3.12.16 environment at: .
		Resolved 2 packages in 155ms
		   Updating https://github.com/pypa/sampleproject (621e4974ca25ce531773def586ba3ed8e736b3fc)
		    Updated https://github.com/pypa/sampleproject (621e4974ca25ce531773def586ba3ed8e736b3fc)
		   Building sampleproject @ git+https://github.com/pypa/sampleproject@621e4974ca25ce531773def586ba3ed8e736b3fc
		      Built sampleproject @ git+https://github.com/pypa/sampleproject@621e4974ca25ce531773def586ba3ed8e736b3fc
		Prepared 2 packages in 9.77s
		Installed 2 packages in 19ms
		 + peppercorn==0.6
		 + sampleproject==4.0.0 (from git+https://github.com/pypa/sampleproject@621e4974ca25ce531773def586ba3ed8e736b3fc)
		"#};
		let mut updates = Vec::new();
		for line in output.lines() {
			if _parse_uv_line(&mut state, line) {
				let names: Vec<_> = state.downloads.iter().map(|(name, _)| name.as_str()).collect();
				updates.push((state.stage, names.join(", ")));
			}
		}
		let expected = [
			(PypiStage::Download, "sampleproject"),
			(PypiStage::Download, ""),
			(PypiStage::Download, "sampleproject"),
			(PypiStage::Download, ""),
			(PypiStage::Install, ""),
		];
		assert_eq!(updates, expected.map(|(stage, names)| (stage, names.to_owned())));
	}
}
