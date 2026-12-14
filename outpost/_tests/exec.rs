use indoc::{formatdoc, indoc};

use crate::_fixtures::{_binary, _install_path, _toml_path, DEV, Fixture, OP};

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
	let fixture = Fixture::new(config).with_lock(lock);
	let name = if cfg!(windows) { "tool.cmd" } else { "tool" };
	fixture.script("github_owner_repo/1.2.3", name, 7);
	let output = fixture.run(OP, &["exec", "github:owner/repo", "--", "tool", "hello", "world"], &[]);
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
	let fixture = Fixture::new(config).with_lock(lock);
	let name = if cfg!(windows) { "tool.cmd" } else { "tool" };
	let relative = format!("bin/{name}");
	fixture.script("github_owner_repo/1.2.3", &relative, 9);
	let output = fixture.run(OP, &["exec", "github:owner/repo", "--", &relative, "nested", "args"], &[]);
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
	let name = if cfg!(windows) { "tool.cmd" } else { "tool" };
	let state = formatdoc! {r#"
	version = 1

	[binaries."github_owner_repo/1.2.3"]
	search_paths = [""]
	binaries = ["{name}"]
	"#};
	let fixture = Fixture::new(config).with_lock(lock).with_state(&state);
	fixture.script("github_owner_repo/1.2.3", name, 7);
	let output = fixture.run(OP, &["exec", "github:owner/repo", "--", "tool", "cached"], &[]);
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
	let name = if cfg!(windows) { "tool.cmd" } else { "tool" };
	let state = formatdoc! {r#"
	version = 1

	[binaries."github_owner_repo/1.2.3"]
	search_paths = [""]
	binaries = ["{name}"]
	"#};
	let fixture = Fixture::new(config).with_lock(lock).with_state(&state);
	fixture.script("github_owner_repo/1.2.3", &format!("bin/{}", name), 7);
	let output = fixture.run(OP, &["exec", "github:owner/repo", "--", "tool", "fallback"], &[]);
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
	let fixture = Fixture::new("").with_lock(lock);
	let name = if cfg!(windows) { "tool.cmd" } else { "tool" };
	fixture.script("github_owner_repo/1.2.3", name, 7);
	let output = fixture.run(OP, &["exec", "github:owner/repo", "--", "tool"], &[]);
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
	let fixture = Fixture::new(config).with_lock(lock).with_state(&state);
	fixture.script("github_owner_repo/1.2.3", name, 7);
	let output = fixture.run(OP, &["exec", "--", "tool", "shimmed"], &[]);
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
	let fixture = Fixture::new(requested)
		.with_lock(lock)
		.with_state(&state.replace("[[shims.tool]]", "[[shims.other]]"));
	fixture.script("github_owner_repo/1.2.3", name, 7);
	let output = fixture.run(OP, &["exec", "--", "tool"], &[]);
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(!output.status.success(), "{stderr}");
	assert!(stderr.contains("no installed tool provides 'tool'"), "{stderr}");
	// indexed, but the config asks for another version
	let fixture = Fixture::new(other).with_lock(lock).with_state(&state);
	fixture.script("github_owner_repo/1.2.3", name, 7);
	let output = fixture.run(OP, &["exec", "--", "tool"], &[]);
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(!output.status.success(), "{stderr}");
	assert!(stderr.contains("'tool' is not installed for 'github:owner/repo@2.0.0'"), "{stderr}");
	// indexed, but the config requests a different tool
	let fixture = Fixture::new(unrelated).with_lock(lock).with_state(&state);
	fixture.script("github_owner_repo/1.2.3", name, 7);
	let output = fixture.run(OP, &["exec", "--", "tool"], &[]);
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(!output.status.success(), "{stderr}");
	assert!(stderr.contains("'tool' is provided by tools that the current config does not request:"), "{stderr}");
	assert!(stderr.contains("github:owner/repo@1.2.3"), "{stderr}");
	// indexed and requested, but the binary is gone
	let fixture = Fixture::new(requested).with_lock(lock).with_state(&state);
	let output = fixture.run(OP, &["exec", "--", "tool"], &[]);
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
		let name = if cfg!(windows) { "tool.cmd" } else { "tool" };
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
		let fixture = Fixture::new(config).with_lock(lock).with_state(&state);
		fixture.script_env("github_owner_repo/1.2.3", name, &["SHARED", "OWN"]);
		// OWN falls back to a variable the fixture passes to op
		let expected = format!("shared {}/own", fixture.config_dir.display());
		for args in [&["exec", "github:owner/repo", "--", "tool"][..], &["exec", "--", "tool"]] {
			let output = fixture.run(OP, args, &[]);
			let stdout = String::from_utf8(output.stdout).unwrap();
			let stderr = String::from_utf8(output.stderr).unwrap();
			assert!(output.status.success(), "{args:?}:\n{stderr}");
			assert!(stdout.contains(&expected), "{args:?}:\n{stdout}");
		}
	}
}

mod github {
	use indoc::formatdoc;

	use super::*;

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
		let fixture = Fixture::new(&base).with_lock(&lock).with_env("dev", &dev).with_env_lock("dev", &dev_lock);
		let name = if cfg!(windows) { "tool.cmd" } else { "tool" };
		fixture.script(&path_a, name, 7);
		fixture.script(&path_b, name, 8);
		let output = fixture.run(OP, &["exec", "github:owner/repo", "--", "tool"], &[DEV]);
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
		let fixture = Fixture::new(&base).with_lock(&lock).with_env("dev", &dev);
		let name = if cfg!(windows) { "tool.cmd" } else { "tool" };
		fixture.script(&path_a, name, 7);
		fixture.script(&path_b, name, 8);
		let output = fixture.run(OP, &["exec", "github:owner/repo", "--", name], &[DEV]);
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

	use super::*;

	#[test]
	fn runs_binary_from_the_version_selected_by_precedence() {
		let path_one = _install_path("", "owner_repo", "1.0.0");
		let path_two = _install_path("", "owner_repo", "2.0.0");
		let path_one_toml = _toml_path(&path_one);
		let path_two_toml = _toml_path(&path_two);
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
		install_path = {path_one_toml}
		binary = "{nested}"

		[[shims.tool]]
		backend = "github"
		api_url = ""
		full_name = "owner/repo"
		lane = ""
		requested = "2.0.0"
		install_path = {path_two_toml}
		binary = "{name}"
		"#};
		let fixture = Fixture::new(&base).with_lock(&lock).with_env("dev", &dev).with_state(&state);
		fixture.script(&path_one, &nested, 7);
		fixture.script(&path_two, name, 8);
		let output = fixture.run(OP, &["exec", "--", "tool"], &[DEV]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert_eq!(output.status.code(), Some(8), "{stderr}");
	}

	#[test]
	fn runs_the_version_locked_by_each_config() {
		let config = indoc! {r#"
		[tools]
		"github:owner/repo" = "latest"
		"#};
		let lock = |version: &str| {
			formatdoc! {r#"
			version = 1

			[[tool]]
			backend = "github"
			api_url = ""
			full_name = "owner/repo"
			lane = ""
			requested = "latest"
			tag_name = "v{version}"
			"#}
		};
		let fixture = Fixture::new(config)
			.with_lock(&lock("1.0.0"))
			.with_env("dev", config)
			.with_env_lock("dev", &lock("2.0.0"));
		fixture.script("github_owner_repo/1.0.0", &_binary("tool"), 7);
		fixture.script("github_owner_repo/2.0.0", &_binary("tool"), 8);
		let output = fixture.run(OP, &["shim"], &[DEV]);
		assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
		for (vars, code) in [(&[][..], 7), (&[DEV][..], 8)] {
			let output = fixture.run(OP, &["exec", "--", "tool"], vars);
			let stderr = String::from_utf8(output.stderr).unwrap();
			assert_eq!(output.status.code(), Some(code), "{vars:?}:\n{stderr}");
		}
	}

	#[test]
	fn runs_renamed_shim_from_the_requested_origin() {
		let origin_a = "https://a.example.com";
		let origin_b = "https://b.example.com";
		let path_a = _install_path(origin_a, "owner_repo", "1.2.3");
		let path_b = _install_path(origin_b, "owner_repo", "1.2.3");
		let path_a_toml = _toml_path(&path_a);
		let path_b_toml = _toml_path(&path_b);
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
		install_path = {path_a_toml}
		binary = "{name}"

		[[shims.tool-two]]
		backend = "github"
		api_url = "{origin_b}"
		full_name = "owner/repo"
		lane = ""
		requested = "1.2.3"
		install_path = {path_b_toml}
		binary = "{name}"
		"#};
		let fixture = Fixture::new(&base).with_lock(&lock).with_env("dev", &dev).with_state(&state);
		fixture.script(&path_a, name, 7);
		fixture.script(&path_b, name, 8);
		let output = fixture.run(OP, &["exec", "--", "tool-two"], &[DEV]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert_eq!(output.status.code(), Some(8), "{stderr}");
	}

	#[test]
	fn fails_when_the_winning_shim_target_is_missing() {
		let origin_a = "https://a.example.com";
		let origin_b = "https://b.example.com";
		let path_a = _install_path(origin_a, "owner_repo", "1.2.3");
		let path_b = _install_path(origin_b, "owner_repo", "1.2.3");
		let path_a_toml = _toml_path(&path_a);
		let path_b_toml = _toml_path(&path_b);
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
		install_path = {path_a_toml}
		binary = "{name}"

		[[shims.tool]]
		backend = "github"
		api_url = "{origin_b}"
		full_name = "owner/repo"
		lane = ""
		requested = "1.2.3"
		install_path = {path_b_toml}
		binary = "{name}"
		"#};
		let fixture = Fixture::new(&base).with_lock(&lock).with_env("dev", &dev).with_state(&state);
		// the winning dev origin has an entry, but its binary is gone
		fixture.script(&path_a, name, 7);
		let output = fixture.run(OP, &["exec", "--", "tool"], &[DEV]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		let missing = fixture.config_dir.join("tools").join(&path_b);
		assert!(!output.status.success(), "{stderr}");
		assert_ne!(output.status.code(), Some(7), "{stderr}");
		assert!(stderr.contains("'tool' was not found in"), "{stderr}");
		assert!(stderr.contains(&missing.display().to_string()), "{stderr}");
	}
}

mod npm {
	use super::*;

	#[test]
	fn runs_tool_with_node_from_its_config() {
		let base = indoc! {r#"
		[tools]
		"core:node" = "24"
		"npm:tool" = "1.0.0"
		"#};
		let dev = indoc! {r#"
		[tools]
		"core:node" = "26"
		"#};
		let lock = indoc! {r#"
		version = 1

		[[tool]]
		backend = "node"
		requested = "24"
		version = "v24.1.0"

		[[tool]]
		backend = "npm"
		name = "tool"
		allow_scripts = false
		requested = "1.0.0"
		version = "1.0.0"
		lockfile_version = 3

		[tool.npm_packages]
		"node_modules/tool" = { version = "1.0.0" }
		"#};
		let dev_lock = indoc! {r#"
		version = 1

		[[tool]]
		backend = "node"
		requested = "26"
		version = "v26.1.0"
		"#};
		let fixture = Fixture::new(base).with_lock(lock).with_env("dev", dev).with_env_lock("dev", dev_lock);
		fixture.write_script("core_node/24.1.0", &_binary("node"), "echo node 24", "echo node 24");
		fixture.write_script("core_node/26.1.0", &_binary("node"), "echo node 26", "echo node 26");
		let tool = format!("node_modules/.bin/{}", _binary("tool"));
		fixture.write_script("npm_tool/1.0.0_0f561464", &tool, "node", "call node");
		let output = fixture.run(OP, &["shim"], &[DEV]);
		assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
		// the dev config comes first but the base config requests the tool
		for args in [&["exec", "npm:tool", "--", "tool"][..], &["exec", "--", "tool"]] {
			let output = fixture.run(OP, args, &[DEV]);
			let stdout = String::from_utf8(output.stdout).unwrap();
			let stderr = String::from_utf8(output.stderr).unwrap();
			assert!(output.status.success(), "{args:?}:\n{stderr}");
			assert!(stdout.contains("node 24"), "{args:?}:\n{stdout}");
		}
	}
}

mod python_shims {
	use indoc::formatdoc;

	use super::*;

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
		let fixture = Fixture::new(config).with_lock(&lock).with_state(&state);
		fixture.script(default_path, &python3, 7);
		fixture.script(freethreaded_path, &python3, 8);
		fixture.script(freethreaded_path, &python3t, 9);
		// the default build comes first in the config
		let output = fixture.run(OP, &["exec", "--", "python3"], &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert_eq!(output.status.code(), Some(7), "{stderr}");
		// the default build lacks this name, so the freethreaded build provides it
		let output = fixture.run(OP, &["exec", "--", "python3.14t"], &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert_eq!(output.status.code(), Some(9), "{stderr}");
		let output = fixture.run(OP, &["exec", "core:python+freethreaded@3.14", "--", "python3"], &[]);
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
		let fixture = Fixture::new(config).with_lock(&lock).with_state(&state);
		fixture.script(install_path, &python3, 7);
		let output = fixture.run(OP, &["exec", "--", "python3"], &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(!output.status.success(), "{stderr}");
		assert_ne!(output.status.code(), Some(7), "{stderr}");
		assert!(stderr.contains("'python3' is not installed for 'core:python@3.14'"), "{stderr}");
	}
}

mod rust_shims {
	use indoc::formatdoc;

	use super::*;

	#[test]
	fn runs_the_version_locked_by_each_config() {
		let config = indoc! {r#"
		[tools]
		"core:rust" = "stable"
		"#};
		let lock = |version: &str| {
			formatdoc! {r#"
			version = 1

			[[tool]]
			backend = "rust"
			profile = "default"
			components = []
			targets = []
			requested = "stable"
			version = "{version}"
			"#}
		};
		let fixture = Fixture::new(config)
			.with_lock(&lock("1.99.0"))
			.with_env("dev", config)
			.with_env_lock("dev", &lock("1.100.1"));
		// every version runs the same rustup proxy
		fixture.script_env("core_rust", &format!("cargo/bin/{}", _binary("rustc")), &["RUSTUP_TOOLCHAIN"]);
		let output = fixture.run(OP, &["shim"], &[DEV]);
		assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
		for (vars, version) in [(&[][..], "1.99.0"), (&[DEV][..], "1.100.1")] {
			let output = fixture.run(OP, &["exec", "--", "rustc"], vars);
			let stdout = String::from_utf8(output.stdout).unwrap();
			let stderr = String::from_utf8(output.stderr).unwrap();
			assert!(output.status.success(), "{vars:?}:\n{stderr}");
			assert!(stdout.contains(version), "{vars:?}:\n{stdout}");
		}
	}
}
