use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use reqwest::Url;
use sha2::{Digest, Sha256};

pub const OP: &str = env!("CARGO_BIN_EXE_op");
pub const DEV: (&str, &str) = ("OUTPOST_ENV", "dev");

pub struct Fixture {
	pub dir: tempfile::TempDir,
	pub config_dir: PathBuf,
	pub cwd: PathBuf,
}

impl Fixture {
	pub fn new(config: &str) -> Self {
		let dir = tempfile::tempdir().unwrap();
		let config_dir = dir.path().join("config");
		std::fs::create_dir_all(&config_dir).unwrap();
		std::fs::write(config_dir.join("outpost.toml"), config).unwrap();
		let cwd = config_dir.clone();
		Self { dir, config_dir, cwd }
	}

	pub fn with_lock(self, lock: &str) -> Self {
		std::fs::write(self.config_dir.join("outpost.lock"), lock).unwrap();
		self
	}

	pub fn lock(&self) -> String {
		std::fs::read_to_string(self.config_dir.join("outpost.lock")).unwrap()
	}

	pub fn with_env(self, env: &str, config: &str) -> Self {
		std::fs::write(self.config_dir.join(format!("outpost.{env}.toml")), config).unwrap();
		self
	}

	pub fn with_env_lock(self, env: &str, lock: &str) -> Self {
		std::fs::write(self.config_dir.join(format!("outpost.{env}.lock")), lock).unwrap();
		self
	}

	pub fn env_lock(&self, env: &str) -> String {
		std::fs::read_to_string(self.config_dir.join(format!("outpost.{env}.lock"))).unwrap()
	}

	pub fn with_state(self, state: &str) -> Self {
		std::fs::write(self.config_dir.join("state.toml"), state).unwrap();
		self
	}

	pub fn state(&self) -> String {
		std::fs::read_to_string(self.config_dir.join("state.toml")).unwrap()
	}

	pub fn script(&self, install_path: impl AsRef<Path>, relative: &str, code: i32) -> PathBuf {
		self.write_script(install_path, relative, &format!("echo \"$@\"\nexit {code}"), &format!("echo %*\r\nexit /b {code}"))
	}

	pub fn script_env(&self, install_path: impl AsRef<Path>, relative: &str, names: &[&str]) -> PathBuf {
		let unix: Vec<_> = names.iter().map(|name| format!("${name}")).collect();
		let windows: Vec<_> = names.iter().map(|name| format!("%{name}%")).collect();
		self.write_script(
			install_path,
			relative,
			&format!("echo \"{}\"", unix.join(" ")),
			&format!("echo {}", windows.join(" ")),
		)
	}

	pub fn write_script(&self, install_path: impl AsRef<Path>, relative: &str, unix: &str, windows: &str) -> PathBuf {
		let path = self.config_dir.join("tools").join(install_path).join(relative);
		std::fs::create_dir_all(path.parent().unwrap()).unwrap();
		let content = if cfg!(windows) {
			format!("@echo off\r\n{windows}\r\n")
		} else {
			format!("#!/bin/sh\n{unix}\n")
		};
		std::fs::write(&path, content).unwrap();
		#[cfg(unix)]
		{
			use std::os::unix::fs::PermissionsExt;
			std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
		}
		path
	}

	pub fn run(&self, program: impl AsRef<OsStr>, args: &[&str], env: &[(&str, &str)]) -> Output {
		let mut command = Command::new(program);
		command.current_dir(&self.cwd).env_clear();
		let inherited = [
			"SYSTEMROOT",
			"PATHEXT",           // uv finds git.exe in PATH only through these extensions
			"LLVM_PROFILE_FILE", // coverage runs write profiles to the path this names
			"GITHUB_TOKEN",      // github limits requests without a token
		];
		for key in inherited {
			if let Some(value) = std::env::var_os(key) {
				command.env(key, value);
			}
		}
		// windows falls back to the unwritable C:\Windows when TEMP is unset
		command.env("TEMP", self.dir.path());
		command.env("OUTPOST_CONFIG_DIR", &self.config_dir).env("OUTPOST_DATA_DIR", &self.config_dir);
		command.args(args).envs(env.iter().copied());
		// uv's relocatable scripts find realpath and dirname in PATH
		if cfg!(unix) {
			let path = env.iter().find(|(name, _)| *name == "PATH").map(|(_, value)| format!("{value}:"));
			command.env("PATH", path.unwrap_or_default() + "/usr/bin:/bin");
		}
		command.output().unwrap()
	}

	// a locked asset skips resolution, so without the lock the next install resolves via the cache
	pub fn forget_lock(&self) {
		for entry in std::fs::read_dir(&self.config_dir).unwrap() {
			let path = entry.unwrap().path();
			let name = path.file_name().unwrap().to_str().unwrap();
			if name.starts_with("outpost.") && name.ends_with(".lock") {
				std::fs::remove_file(path).unwrap();
			}
		}
	}
}

pub fn _install_path(api_url: &str, repo: &str, version: &str) -> PathBuf {
	let suffix = if api_url.is_empty() {
		String::new()
	} else {
		let digest = Sha256::digest(Url::parse(api_url).unwrap().as_str());
		let hash: String = digest.iter().take(4).map(|byte| format!("{byte:02x}")).collect();
		format!("_{hash}")
	};
	PathBuf::from(format!("github_{repo}{suffix}")).join(version)
}

// quotes the path the way toml writes it
pub fn _toml_path(path: &Path) -> String {
	toml_edit::Value::from(path.display().to_string()).to_string()
}

pub fn _binary(name: &str) -> String {
	if cfg!(windows) { format!("{name}.cmd") } else { name.to_owned() }
}
