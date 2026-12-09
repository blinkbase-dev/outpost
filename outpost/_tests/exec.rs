use std::path::PathBuf;
use std::process::{Command, Output};

use indoc::{formatdoc, indoc};

struct Fixture {
	_dir: tempfile::TempDir,
	config_dir: PathBuf,
}

impl Fixture {
	fn new(config: &str, lock: &str) -> Self {
		let dir = tempfile::tempdir().unwrap();
		let config_dir = dir.path().join("config");
		std::fs::create_dir_all(&config_dir).unwrap();
		std::fs::write(config_dir.join("outpost.toml"), config).unwrap();
		std::fs::write(config_dir.join("outpost.lock"), lock).unwrap();
		Self { _dir: dir, config_dir }
	}

	fn script(&self, install_path: &str, relative: &str, code: i32) {
		self.write_script(install_path, relative, &format!("echo \"$@\"\nexit {code}"), &format!("echo %*\r\nexit /b {code}"));
	}

	fn script_env(&self, install_path: &str, relative: &str, names: &[&str]) {
		let unix: Vec<_> = names.iter().map(|name| format!("${name}")).collect();
		let windows: Vec<_> = names.iter().map(|name| format!("%{name}%")).collect();
		self.write_script(
			install_path,
			relative,
			&format!("echo \"{}\"", unix.join(" ")),
			&format!("echo {}", windows.join(" ")),
		);
	}

	fn write_script(&self, install_path: &str, relative: &str, unix: &str, windows: &str) {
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
	}

	fn run(&self, args: &[&str], env: Option<&str>) -> Output {
		let mut command = Command::new(env!("CARGO_BIN_EXE_op"));
		command.args(args).current_dir(&self.config_dir).env_clear();
		#[cfg(windows)]
		if let Some(value) = std::env::var_os("SystemRoot") {
			command.env("SystemRoot", value);
		}
		// coverage runs write profiles to the path this names
		if let Some(value) = std::env::var_os("LLVM_PROFILE_FILE") {
			command.env("LLVM_PROFILE_FILE", value);
		}
		command.env("OUTPOST_CONFIG_DIR", &self.config_dir).env("OUTPOST_DATA_DIR", &self.config_dir);
		if let Some(env) = env {
			command.env("OUTPOST_ENV", env);
		}
		command.output().unwrap()
	}
}

#[test]
fn runs_tool_and_forwards_args() {
	let config = indoc! {r#"
	[tools]
	"github:owner/repo" = "1.2.3"
	"#};
	let lock = indoc! {r#"
	version = 1

	[[tool]]
	backend = "github"
	api_url = ""
	full_name = "owner/repo"
	lane = ""
	requested = "1.2.3"
	tag_name = "v1.2.3"
	"#};
	let fixture = Fixture::new(config, lock);
	let name = if cfg!(windows) { "tool.cmd" } else { "tool" };
	fixture.script("github_owner_repo/1.2.3", name, 7);
	let output = fixture.run(&["exec", "github:owner/repo", "--", "tool", "hello", "world"], None);
	let stdout = String::from_utf8(output.stdout).unwrap();
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert_eq!(output.status.code(), Some(7), "{stderr}");
	assert!(stdout.contains("hello world"), "{stdout}");
}

#[test]
fn runs_nested_binary_and_forwards_args() {
	let config = indoc! {r#"
	[tools]
	"github:owner/repo" = "1.2.3"
	"#};
	let lock = indoc! {r#"
	version = 1

	[[tool]]
	backend = "github"
	api_url = ""
	full_name = "owner/repo"
	lane = ""
	requested = "1.2.3"
	tag_name = "v1.2.3"
	"#};
	let fixture = Fixture::new(config, lock);
	let name = if cfg!(windows) { "tool.cmd" } else { "tool" };
	let relative = format!("bin/{name}");
	fixture.script("github_owner_repo/1.2.3", &relative, 9);
	let output = fixture.run(&["exec", "github:owner/repo", "--", &relative, "nested", "args"], None);
	let stdout = String::from_utf8(output.stdout).unwrap();
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert_eq!(output.status.code(), Some(9), "{stderr}");
	assert!(stdout.contains("nested args"), "{stdout}");
}

#[test]
fn runs_from_cached_index() {
	let config = r#"[tools]
"github:owner/repo" = "1.2.3"
"#;
	let lock = r#"
version = 1

[[tool]]
backend = "github"
api_url = ""
full_name = "owner/repo"
lane = ""
requested = "1.2.3"
tag_name = "v1.2.3"
"#;
	let fixture = Fixture::new(config, lock);
	let name = if cfg!(windows) { "tool.cmd" } else { "tool" };
	fixture.script("github_owner_repo/1.2.3", name, 7);
	let state = formatdoc! {r#"
	version = 1

	[binaries."github_owner_repo/1.2.3"]
	search_paths = [""]
	binaries = ["{name}"]
	"#};
	std::fs::write(fixture.config_dir.join("state.toml"), state).unwrap();
	let output = fixture.run(&["exec", "github:owner/repo", "--", "tool", "cached"], None);
	let stdout = String::from_utf8(output.stdout).unwrap();
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert_eq!(output.status.code(), Some(7), "{stderr}");
	assert!(stdout.contains("cached"), "{stdout}");
}

#[test]
fn falls_back_when_cached_match_is_missing() {
	let config = r#"[tools]
"github:owner/repo" = "1.2.3"
"#;
	let lock = r#"
version = 1

[[tool]]
backend = "github"
api_url = ""
full_name = "owner/repo"
lane = ""
requested = "1.2.3"
tag_name = "v1.2.3"
"#;
	let fixture = Fixture::new(config, lock);
	let name = if cfg!(windows) { "tool.cmd" } else { "tool" };
	fixture.script("github_owner_repo/1.2.3", &format!("bin/{}", name), 7);
	let state = formatdoc! {r#"
	version = 1

	[binaries."github_owner_repo/1.2.3"]
	search_paths = [""]
	binaries = ["{name}"]
	"#};
	std::fs::write(fixture.config_dir.join("state.toml"), state).unwrap();
	let output = fixture.run(&["exec", "github:owner/repo", "--", "tool", "fallback"], None);
	let stdout = String::from_utf8(output.stdout).unwrap();
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert_eq!(output.status.code(), Some(7), "{stderr}");
	assert!(stdout.contains("fallback"), "{stdout}");
}

#[test]
fn reports_tool_not_requested() {
	let lock = r#"
version = 1

[[tool]]
backend = "github"
api_url = ""
full_name = "owner/repo"
lane = ""
requested = "1.2.3"
tag_name = "v1.2.3"
"#;
	let fixture = Fixture::new("", lock);
	let name = if cfg!(windows) { "tool.cmd" } else { "tool" };
	fixture.script("github_owner_repo/1.2.3", name, 7);
	let output = fixture.run(&["exec", "github:owner/repo", "--", "tool"], None);
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(!output.status.success());
	assert!(stderr.contains("is not requested by the current config"), "{stderr}");
}

#[test]
fn runs_shim_from_shims() {
	let config = r#"[tools]
"github:owner/repo" = "1.2.3"
"#;
	let lock = r#"
version = 1

[[tool]]
backend = "github"
api_url = ""
full_name = "owner/repo"
lane = ""
requested = "1.2.3"
tag_name = "v1.2.3"
"#;
	let fixture = Fixture::new(config, lock);
	let name = if cfg!(windows) { "tool.cmd" } else { "tool" };
	fixture.script("github_owner_repo/1.2.3", name, 7);
	let state = format!(
		r#"version = 1
[[shims.tool]]
backend = "github"
api_url = ""
full_name = "owner/repo"
lane = ""
requested = "1.2.3"
install_path = "github_owner_repo/1.2.3"
binary = "{name}"
"#
	);
	std::fs::write(fixture.config_dir.join("state.toml"), &state).unwrap();
	let output = fixture.run(&["exec", "--shim", "--", "tool", "shimmed"], None);
	let stdout = String::from_utf8(output.stdout).unwrap();
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert_eq!(output.status.code(), Some(7), "{stderr}");
	assert!(stdout.contains("shimmed"), "{stdout}");
}

#[test]
fn reports_shim_failures() {
	let requested = r#"[tools]
"github:owner/repo" = "1.2.3"
"#;
	let other = r#"[tools]
"github:owner/repo" = "2.0.0"
"#;
	let unrelated = r#"[tools]
"github:other/repo" = "1.2.3"
"#;
	let lock = r#"
version = 1

[[tool]]
backend = "github"
api_url = ""
full_name = "owner/repo"
lane = ""
requested = "1.2.3"
tag_name = "v1.2.3"
"#;
	let name = if cfg!(windows) { "tool.cmd" } else { "tool" };
	let state = format!(
		r#"version = 1
[[shims.tool]]
backend = "github"
api_url = ""
full_name = "owner/repo"
lane = ""
requested = "1.2.3"
install_path = "github_owner_repo/1.2.3"
binary = "{name}"
"#
	);
	// the shim name is not indexed
	let fixture = Fixture::new(requested, lock);
	fixture.script("github_owner_repo/1.2.3", name, 7);
	std::fs::write(fixture.config_dir.join("state.toml"), state.replace("[[shims.tool]]", "[[shims.other]]")).unwrap();
	let output = fixture.run(&["exec", "--shim", "--", "tool"], None);
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(!output.status.success(), "{stderr}");
	assert!(stderr.contains("no installed tool provides 'tool'"), "{stderr}");
	// indexed, but the config asks for another version
	let fixture = Fixture::new(other, lock);
	fixture.script("github_owner_repo/1.2.3", name, 7);
	std::fs::write(fixture.config_dir.join("state.toml"), &state).unwrap();
	let output = fixture.run(&["exec", "--shim", "--", "tool"], None);
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(!output.status.success(), "{stderr}");
	assert!(stderr.contains("'tool' is not installed for 'github:owner/repo@2.0.0'"), "{stderr}");
	// indexed, but the config requests a different tool
	let fixture = Fixture::new(unrelated, lock);
	fixture.script("github_owner_repo/1.2.3", name, 7);
	std::fs::write(fixture.config_dir.join("state.toml"), &state).unwrap();
	let output = fixture.run(&["exec", "--shim", "--", "tool"], None);
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(!output.status.success(), "{stderr}");
	assert!(stderr.contains("'tool' is provided by tools that the current config does not request:"), "{stderr}");
	assert!(stderr.contains("github:owner/repo@1.2.3"), "{stderr}");
	// indexed and requested, but the binary is gone
	let fixture = Fixture::new(requested, lock);
	std::fs::write(fixture.config_dir.join("state.toml"), &state).unwrap();
	let output = fixture.run(&["exec", "--shim", "--", "tool"], None);
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(!output.status.success(), "{stderr}");
	assert!(stderr.contains("'tool' was not found in"), "{stderr}");
}

mod env {
	use indoc::{formatdoc, indoc};

	use super::*;

	#[test]
	fn runs_tools_with_env() {
		let config = indoc! {r#"
		[tools]
		"github:owner/repo" = { version = "1.2.3", env = { OWN = "${OUTPOST_CONFIG_DIR}/own" } }

		[env]
		SHARED = "shared"
		"#};
		let lock = indoc! {r#"
		version = 1

		[[tool]]
		backend = "github"
		api_url = ""
		full_name = "owner/repo"
		lane = ""
		requested = "1.2.3"
		tag_name = "v1.2.3"
		"#};
		let fixture = Fixture::new(config, lock);
		let name = if cfg!(windows) { "tool.cmd" } else { "tool" };
		fixture.script_env("github_owner_repo/1.2.3", name, &["SHARED", "OWN"]);
		let state = formatdoc! {r#"
		version = 1

		[[shims.tool]]
		backend = "github"
		api_url = ""
		full_name = "owner/repo"
		lane = ""
		requested = "1.2.3"
		install_path = "github_owner_repo/1.2.3"
		binary = "{name}"
		"#};
		std::fs::write(fixture.config_dir.join("state.toml"), state).unwrap();
		// OWN falls back to a variable the fixture passes to op
		let expected = format!("shared {}/own", fixture.config_dir.display());
		for args in [&["exec", "github:owner/repo", "--", "tool"][..], &["exec", "--shim", "--", "tool"]] {
			let output = fixture.run(args, None);
			let stdout = String::from_utf8(output.stdout).unwrap();
			let stderr = String::from_utf8(output.stderr).unwrap();
			assert!(output.status.success(), "{args:?}:\n{stderr}");
			assert!(stdout.contains(&expected), "{args:?}:\n{stdout}");
		}
	}
}

mod github {
	use indoc::formatdoc;
	use sha2::{Digest, Sha256};

	use super::*;

	pub fn _install_path(api_url: &str, repo: &str, version: &str) -> String {
		let suffix = if api_url.is_empty() {
			String::new()
		} else {
			let digest = Sha256::digest(api_url.as_bytes());
			let hash: String = digest.iter().take(4).map(|byte| format!("{byte:02x}")).collect();
			format!("_{hash}")
		};
		format!("github_{repo}{suffix}/{version}")
	}

	#[test]
	fn runs_tool_from_the_requested_origin() {
		let origin_a = "https://a.example.com";
		let origin_b = "https://b.example.com";
		let path_a = _install_path(origin_a, "owner_repo", "1.2.3");
		let path_b = _install_path(origin_b, "owner_repo", "1.2.3");
		let base = formatdoc! {r#"
		[tools]
		"github:owner/repo" = {{ version = "1.2.3", api_url = "{origin_a}" }}
		"#};
		let dev = formatdoc! {r#"
		[tools]
		"github:owner/repo" = {{ version = "1.2.3", api_url = "{origin_b}" }}
		"#};
		let lock = formatdoc! {r#"
		version = 1

		[[tool]]
		backend = "github"
		api_url = "{origin_a}"
		full_name = "owner/repo"
		lane = ""
		requested = "1.2.3"
		tag_name = "v1.2.3"
		"#};
		// the dev config pins its request in its own lock
		let dev_lock = formatdoc! {r#"
		version = 1

		[[tool]]
		backend = "github"
		api_url = "{origin_b}"
		full_name = "owner/repo"
		lane = ""
		requested = "1.2.3"
		tag_name = "v1.2.3"
		"#};
		let fixture = Fixture::new(&base, &lock);
		std::fs::write(fixture.config_dir.join("outpost.dev.toml"), &dev).unwrap();
		std::fs::write(fixture.config_dir.join("outpost.dev.lock"), &dev_lock).unwrap();
		let name = if cfg!(windows) { "tool.cmd" } else { "tool" };
		fixture.script(&path_a, name, 7);
		fixture.script(&path_b, name, 8);
		let output = fixture.run(&["exec", "github:owner/repo", "--", "tool"], Some("dev"));
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert_eq!(output.status.code(), Some(8), "{stderr}");
	}

	#[test]
	fn fails_when_the_requested_origin_is_not_installed() {
		let origin_a = "https://a.example.com";
		let origin_b = "https://b.example.com";
		let path_a = _install_path(origin_a, "owner_repo", "1.2.3");
		let path_b = _install_path(origin_b, "owner_repo", "1.2.3");
		let base = formatdoc! {r#"
		[tools]
		"github:owner/repo" = {{ version = "1.2.3", api_url = "{origin_a}" }}
		"#};
		let dev = formatdoc! {r#"
		[tools]
		"github:owner/repo" = {{ version = "1.2.3", api_url = "{origin_b}" }}
		"#};
		// the base lock pins the dev origin too but exec only reads the dev lock
		let lock = formatdoc! {r#"
		version = 1

		[[tool]]
		backend = "github"
		api_url = "{origin_a}"
		full_name = "owner/repo"
		lane = ""
		requested = "1.2.3"
		tag_name = "v1.2.3"

		[[tool]]
		backend = "github"
		api_url = "{origin_b}"
		full_name = "owner/repo"
		lane = ""
		requested = "1.2.3"
		tag_name = "v1.2.3"
		"#};
		let fixture = Fixture::new(&base, &lock);
		std::fs::write(fixture.config_dir.join("outpost.dev.toml"), &dev).unwrap();
		let name = if cfg!(windows) { "tool.cmd" } else { "tool" };
		fixture.script(&path_a, name, 7);
		fixture.script(&path_b, name, 8);
		let output = fixture.run(&["exec", "github:owner/repo", "--", name], Some("dev"));
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(!output.status.success(), "{stderr}");
		assert_ne!(output.status.code(), Some(7), "{stderr}");
		assert_ne!(output.status.code(), Some(8), "{stderr}");
		assert!(stderr.contains("'github:owner/repo' is not installed"), "{stderr}");
		assert!(stderr.contains("outpost.dev.toml"), "{stderr}");
	}
}

mod github_shims {
	use indoc::formatdoc;

	use super::github::_install_path;
	use super::*;

	#[test]
	fn runs_binary_from_the_version_selected_by_precedence() {
		let path_one = _install_path("", "owner_repo", "1.0.0");
		let path_two = _install_path("", "owner_repo", "2.0.0");
		let base = formatdoc! {r#"
		[tools]
		"github:owner/repo" = "1.0.0"
		"#};
		let dev = formatdoc! {r#"
		[tools]
		"github:owner/repo" = "2.0.0"
		"#};
		let lock = formatdoc! {r#"
		version = 1

		[[tool]]
		backend = "github"
		api_url = ""
		full_name = "owner/repo"
		lane = ""
		requested = "1.0.0"
		tag_name = "v1.0.0"

		[[tool]]
		backend = "github"
		api_url = ""
		full_name = "owner/repo"
		lane = ""
		requested = "2.0.0"
		tag_name = "v2.0.0"
		"#};
		let name = if cfg!(windows) { "tool.cmd" } else { "tool" };
		let nested = format!("bin/{name}");
		let state = formatdoc! {r#"
		version = 1
		[[shims.tool]]
		backend = "github"
		api_url = ""
		full_name = "owner/repo"
		lane = ""
		requested = "1.0.0"
		install_path = "{path_one}"
		binary = "{nested}"

		[[shims.tool]]
		backend = "github"
		api_url = ""
		full_name = "owner/repo"
		lane = ""
		requested = "2.0.0"
		install_path = "{path_two}"
		binary = "{name}"
		"#};
		let fixture = Fixture::new(&base, &lock);
		std::fs::write(fixture.config_dir.join("outpost.dev.toml"), &dev).unwrap();
		fixture.script(&path_one, &nested, 7);
		fixture.script(&path_two, name, 8);
		std::fs::write(fixture.config_dir.join("state.toml"), &state).unwrap();
		let output = fixture.run(&["exec", "--shim", "--", "tool"], Some("dev"));
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert_eq!(output.status.code(), Some(8), "{stderr}");
	}

	#[test]
	fn runs_renamed_shim_from_the_requested_origin() {
		let origin_a = "https://a.example.com";
		let origin_b = "https://b.example.com";
		let path_a = _install_path(origin_a, "owner_repo", "1.2.3");
		let path_b = _install_path(origin_b, "owner_repo", "1.2.3");
		let name = if cfg!(windows) { "tool.cmd" } else { "tool" };
		let base = formatdoc! {r#"
		[tools]
		"github:owner/repo" = {{ version = "1.2.3", api_url = "{origin_a}" }}
		"#};
		let dev = formatdoc! {r#"
		[tools]
		"github:owner/repo" = {{ version = "1.2.3", api_url = "{origin_b}", rename_shims = {{ "{name}" = "tool-two" }} }}
		"#};
		let lock = formatdoc! {r#"
		version = 1

		[[tool]]
		backend = "github"
		api_url = "{origin_a}"
		full_name = "owner/repo"
		lane = ""
		requested = "1.2.3"
		tag_name = "v1.2.3"

		[[tool]]
		backend = "github"
		api_url = "{origin_b}"
		full_name = "owner/repo"
		lane = ""
		requested = "1.2.3"
		tag_name = "v1.2.3"
		"#};
		let state = formatdoc! {r#"
		version = 1
		[[shims.tool]]
		backend = "github"
		api_url = "{origin_a}"
		full_name = "owner/repo"
		lane = ""
		requested = "1.2.3"
		install_path = "{path_a}"
		binary = "{name}"

		[[shims.tool-two]]
		backend = "github"
		api_url = "{origin_b}"
		full_name = "owner/repo"
		lane = ""
		requested = "1.2.3"
		install_path = "{path_b}"
		binary = "{name}"
		"#};
		let fixture = Fixture::new(&base, &lock);
		std::fs::write(fixture.config_dir.join("outpost.dev.toml"), &dev).unwrap();
		fixture.script(&path_a, name, 7);
		fixture.script(&path_b, name, 8);
		std::fs::write(fixture.config_dir.join("state.toml"), &state).unwrap();
		let output = fixture.run(&["exec", "--shim", "--", "tool-two"], Some("dev"));
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert_eq!(output.status.code(), Some(8), "{stderr}");
	}

	#[test]
	fn fails_when_the_winning_shim_target_is_missing() {
		let origin_a = "https://a.example.com";
		let origin_b = "https://b.example.com";
		let path_a = _install_path(origin_a, "owner_repo", "1.2.3");
		let path_b = _install_path(origin_b, "owner_repo", "1.2.3");
		let name = if cfg!(windows) { "tool.cmd" } else { "tool" };
		let base = formatdoc! {r#"
		[tools]
		"github:owner/repo" = {{ version = "1.2.3", api_url = "{origin_a}" }}
		"#};
		let dev = formatdoc! {r#"
		[tools]
		"github:owner/repo" = {{ version = "1.2.3", api_url = "{origin_b}" }}
		"#};
		let lock = formatdoc! {r#"
		version = 1

		[[tool]]
		backend = "github"
		api_url = "{origin_a}"
		full_name = "owner/repo"
		lane = ""
		requested = "1.2.3"
		tag_name = "v1.2.3"

		[[tool]]
		backend = "github"
		api_url = "{origin_b}"
		full_name = "owner/repo"
		lane = ""
		requested = "1.2.3"
		tag_name = "v1.2.3"
		"#};
		let state = formatdoc! {r#"
		version = 1
		[[shims.tool]]
		backend = "github"
		api_url = "{origin_a}"
		full_name = "owner/repo"
		lane = ""
		requested = "1.2.3"
		install_path = "{path_a}"
		binary = "{name}"

		[[shims.tool]]
		backend = "github"
		api_url = "{origin_b}"
		full_name = "owner/repo"
		lane = ""
		requested = "1.2.3"
		install_path = "{path_b}"
		binary = "{name}"
		"#};
		let fixture = Fixture::new(&base, &lock);
		std::fs::write(fixture.config_dir.join("outpost.dev.toml"), &dev).unwrap();
		// the winning dev origin has an entry, but its binary is gone
		fixture.script(&path_a, name, 7);
		std::fs::write(fixture.config_dir.join("state.toml"), &state).unwrap();
		let output = fixture.run(&["exec", "--shim", "--", "tool"], Some("dev"));
		let stderr = String::from_utf8(output.stderr).unwrap();
		let missing = fixture.config_dir.join("tools").join(&path_b);
		assert!(!output.status.success(), "{stderr}");
		assert_ne!(output.status.code(), Some(7), "{stderr}");
		assert!(stderr.contains("'tool' was not found in"), "{stderr}");
		assert!(stderr.contains(&missing.display().to_string()), "{stderr}");
	}
}

mod python_shims {
	use indoc::formatdoc;

	use super::*;

	fn _binary(name: &str) -> String {
		if cfg!(windows) { format!("{name}.cmd") } else { name.to_owned() }
	}

	#[test]
	fn runs_binary_from_the_variant_selected_by_precedence() {
		let default_path = "core_python/3.14.10+20261124";
		let freethreaded_path = "core_python/3.14.10+20261124+freethreaded";
		let (python3, python3t) = (_binary("python3"), _binary("python3.14t"));
		let config = indoc! {r#"
		[tools]
		"core:python" = "3.14"
		"core:python+freethreaded" = "3.14"
		"#};
		let lock = formatdoc! {r#"
		version = 1

		[[tool]]
		backend = "python"
		variant = ""
		x86_64_level = "v1"
		requested = "3.14"
		version = "3.14.10"
		build = "20261124"

		[[tool]]
		backend = "python"
		variant = "freethreaded"
		x86_64_level = "v1"
		requested = "3.14"
		version = "3.14.10"
		build = "20261124"
		"#};
		let state = formatdoc! {r#"
		version = 1
		[[shims.python3]]
		backend = "python"
		variant = ""
		x86_64_level = "v1"
		requested = "3.14"
		install_path = "{default_path}"
		binary = "{python3}"

		[[shims.python3]]
		backend = "python"
		variant = "freethreaded"
		x86_64_level = "v1"
		requested = "3.14"
		install_path = "{freethreaded_path}"
		binary = "{python3}"

		[[shims."python3.14t"]]
		backend = "python"
		variant = "freethreaded"
		x86_64_level = "v1"
		requested = "3.14"
		install_path = "{freethreaded_path}"
		binary = "{python3t}"
		"#};
		let fixture = Fixture::new(config, &lock);
		fixture.script(default_path, &python3, 7);
		fixture.script(freethreaded_path, &python3, 8);
		fixture.script(freethreaded_path, &python3t, 9);
		std::fs::write(fixture.config_dir.join("state.toml"), &state).unwrap();
		// the default build comes first in the config
		let output = fixture.run(&["exec", "--shim", "--", "python3"], None);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert_eq!(output.status.code(), Some(7), "{stderr}");
		// the default build lacks this name, so the freethreaded build provides it
		let output = fixture.run(&["exec", "--shim", "--", "python3.14t"], None);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert_eq!(output.status.code(), Some(9), "{stderr}");
		let output = fixture.run(&["exec", "core:python+freethreaded@3.14", "--", "python3"], None);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert_eq!(output.status.code(), Some(8), "{stderr}");
	}

	#[test]
	fn fails_when_the_requested_version_of_the_variant_is_not_installed() {
		let install_path = "core_python/3.13.5+20261124";
		let python3 = _binary("python3");
		let config = indoc! {r#"
		[tools]
		"core:python" = "3.14"
		"#};
		let lock = formatdoc! {r#"
		version = 1

		[[tool]]
		backend = "python"
		variant = ""
		x86_64_level = "v1"
		requested = "3.13"
		version = "3.13.5"
		build = "20261124"
		"#};
		let state = formatdoc! {r#"
		version = 1
		[[shims.python3]]
		backend = "python"
		variant = ""
		x86_64_level = "v1"
		requested = "3.13"
		install_path = "{install_path}"
		binary = "{python3}"
		"#};
		let fixture = Fixture::new(config, &lock);
		fixture.script(install_path, &python3, 7);
		std::fs::write(fixture.config_dir.join("state.toml"), &state).unwrap();
		let output = fixture.run(&["exec", "--shim", "--", "python3"], None);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(!output.status.success(), "{stderr}");
		assert_ne!(output.status.code(), Some(7), "{stderr}");
		assert!(stderr.contains("'python3' is not installed for 'core:python@3.14'"), "{stderr}");
	}
}
