use indoc::indoc;

use crate::_fixtures::{_binary, _install_path, DEV, Fixture, OP};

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
	fixture.script("github_owner_repo/1.2.3", &_binary("bin/tool"), 7);
	let output = fixture.run(OP, &["shim"], &[]);
	assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
	for args in [
		&["exec", "github:owner/repo", "--", "tool", "hello", "world"][..],
		&["exec", "github:owner/repo", "--", &_binary("bin/tool"), "hello", "world"],
		&["exec", "--", "tool", "hello", "world"],
	] {
		let output = fixture.run(OP, args, &[]);
		let stdout = String::from_utf8(output.stdout).unwrap();
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert_eq!(output.status.code(), Some(7), "{args:?}:\n{stderr}");
		assert!(stdout.contains("hello world"), "{args:?}:\n{stdout}");
	}
}

#[test]
fn reports_failures() {
	let config = indoc! {r#"
	[tools]
	"github:owner/repo" = { version = "1.2.3", expose = ["removed*", "tool*"] }
	"github:owner/unindexed" = "1.2.3"
	"#};
	let other_version = indoc! {r#"
	[tools]
	"github:owner/repo" = "2.0.0"
	"#};
	let other_tool = indoc! {r#"
	[tools]
	"github:other/repo" = "1.2.3"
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

	[[tool]]
	backend = "github"
	api_url = ""
	full_name = "owner/unindexed"
	lane = ""
	requested = "1.2.3"
	tag_name = "v1.2.3"
	"#};
	let fixture = Fixture::new(config).with_lock(lock);
	fixture.script("github_owner_repo/1.2.3", &_binary("bin/hidden"), 7);
	let removed = fixture.script("github_owner_repo/1.2.3", &_binary("removed"), 7);
	fixture.script("github_owner_repo/1.2.3", &_binary("tool"), 7);
	let output = fixture.run(OP, &["shim"], &[]);
	assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
	// these changes are made after indexing, so the index is out of date
	std::fs::remove_file(removed).unwrap();
	fixture.script("github_owner_unindexed/1.2.3", &_binary("tool"), 7);
	#[rustfmt::skip]
	let cases = [
		(config, &["exec", "github:owner/repo", "--", "removed"][..], "'removed' was not found in"),
		(config, &["exec", "github:owner/repo", "--", "hidden"], "'hidden' was not found in"),
		(config, &["exec", "github:owner/repo", "--", &_binary("bin/hidden")], "was not found in"),
		(config, &["exec", "github:owner/unindexed", "--", "tool"], "'github:owner/unindexed' has no indexed binaries"),
		(other_version, &["exec", "github:owner/repo", "--", "tool"], "'github:owner/repo' is not installed"),
		(other_tool, &["exec", "github:owner/repo", "--", "tool"], "'github:owner/repo' is not requested by the current config"),
		(config, &["exec", "--", "unknown"], "no installed tool provides 'unknown'"),
		(config, &["exec", "--", "removed"], "'removed' was not found in"),
		(other_version, &["exec", "--", "tool"], "'tool' is not installed for 'github:owner/repo@2.0.0'"),
		(other_tool, &["exec", "--", "tool"], "'tool' is provided by tools that the current config does not request:\n  github:owner/repo@1.2.3"),
	];
	for (config, args, error) in cases {
		std::fs::write(fixture.config_dir.join("outpost.toml"), config).unwrap();
		let output = fixture.run(OP, args, &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert_eq!(output.status.code(), Some(1), "{args:?}:\n{stderr}");
		assert!(stderr.contains(error), "{args:?}:\n{stderr}");
	}
}

mod env {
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
		let fixture = Fixture::new(config).with_lock(lock);
		fixture.script_env("github_owner_repo/1.2.3", &_binary("tool"), &["SHARED", "OWN"]);
		let output = fixture.run(OP, &["shim"], &[]);
		assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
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
		let name = _binary("tool");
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
		fixture.script(&path_a, &name, 7);
		fixture.script(&path_b, &name, 8);
		let output = fixture.run(OP, &["shim"], &[DEV]);
		assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
		for args in [&["exec", "github:owner/repo", "--", "tool"][..], &["exec", "--", "tool-two"]] {
			let output = fixture.run(OP, args, &[DEV]);
			let stderr = String::from_utf8(output.stderr).unwrap();
			assert_eq!(output.status.code(), Some(8), "{args:?}:\n{stderr}");
		}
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
		fixture.script("github_owner_repo/1.0.0", &_binary("bin/tool"), 7);
		let dev_tool = fixture.script("github_owner_repo/2.0.0", &_binary("tool"), 8);
		let output = fixture.run(OP, &["shim"], &[DEV]);
		assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
		let commands = [&["exec", "github:owner/repo", "--", "tool"][..], &["exec", "--", "tool"]];
		for args in commands {
			for (vars, code) in [(&[][..], 7), (&[DEV][..], 8)] {
				let output = fixture.run(OP, args, vars);
				let stderr = String::from_utf8(output.stderr).unwrap();
				assert_eq!(output.status.code(), Some(code), "{args:?} {vars:?}:\n{stderr}");
			}
		}
		// the other version must not run when the locked one is gone
		std::fs::remove_file(dev_tool).unwrap();
		for args in commands {
			let output = fixture.run(OP, args, &[DEV]);
			let stderr = String::from_utf8(output.stderr).unwrap();
			assert_eq!(output.status.code(), Some(1), "{args:?}:\n{stderr}");
			assert!(stderr.contains("'tool' was not found in"), "{args:?}:\n{stderr}");
			assert!(stderr.contains("2.0.0"), "{args:?}:\n{stderr}");
		}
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
		let base_without_node = indoc! {r#"
		[tools]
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
		git = ""
		registry = ""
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
		let base_node = fixture.write_script("core_node/24.1.0", &_binary("node"), "echo node 24", "echo node 24");
		fixture.write_script("core_node/26.1.0", &_binary("node"), "echo node 26", "echo node 26");
		fixture.write_script("npm_tool/1.0.0_0f561464", &_binary("node_modules/.bin/tool"), "node", "call node");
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
		// node from the dev config must not run the tool when the base config has none
		std::fs::remove_file(base_node).unwrap();
		#[rustfmt::skip]
		let cases = [
			(base, &["exec", "npm:tool", "--", "tool"][..], "'core:node@24' is not installed"),
			(base_without_node, &["exec", "--", "tool"], "npm tools need node, add 'core:node' to the config"),
		];
		for (config, args, error) in cases {
			std::fs::write(fixture.config_dir.join("outpost.toml"), config).unwrap();
			let output = fixture.run(OP, args, &[DEV]);
			let stderr = String::from_utf8(output.stderr).unwrap();
			assert_eq!(output.status.code(), Some(1), "{args:?}:\n{stderr}");
			assert!(stderr.contains(error), "{args:?}:\n{stderr}");
		}
	}
}

mod python {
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
		let lock = indoc! {r#"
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
		let fixture = Fixture::new(config).with_lock(lock);
		fixture.script(default_path, &python3, 7);
		fixture.script(freethreaded_path, &python3, 8);
		fixture.script(freethreaded_path, &python3t, 9);
		let output = fixture.run(OP, &["shim"], &[]);
		assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
		for (args, code) in [
			(&["exec", "core:python", "--", "python3"][..], 7),
			(&["exec", "core:python+freethreaded@3.14", "--", "python3"], 8),
			(&["exec", "core:python+freethreaded@3.14", "--", "python3.14t"], 9),
			// the default build comes first in the config
			(&["exec", "--", "python3"], 7),
			// python3.14t is provided only by the freethreaded build
			(&["exec", "--", "python3.14t"], 9),
		] {
			let output = fixture.run(OP, args, &[]);
			let stderr = String::from_utf8(output.stderr).unwrap();
			assert_eq!(output.status.code(), Some(code), "{args:?}:\n{stderr}");
		}
	}
}

mod rust {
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
			requested = "=stable"
			version = "{version}"
			"#}
		};
		let fixture = Fixture::new(config)
			.with_lock(&lock("1.99.0"))
			.with_env("dev", config)
			.with_env_lock("dev", &lock("1.100.1"));
		// every version runs the same rustup proxy
		fixture.script_env("core_rust", &_binary("cargo/bin/rustc"), &["RUSTUP_TOOLCHAIN"]);
		let output = fixture.run(OP, &["shim"], &[DEV]);
		assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
		for args in [&["exec", "core:rust", "--", "rustc"][..], &["exec", "--", "rustc"]] {
			for (vars, version) in [(&[][..], "1.99.0"), (&[DEV][..], "1.100.1")] {
				let output = fixture.run(OP, args, vars);
				let stdout = String::from_utf8(output.stdout).unwrap();
				let stderr = String::from_utf8(output.stderr).unwrap();
				assert!(output.status.success(), "{args:?} {vars:?}:\n{stderr}");
				assert!(stdout.contains(version), "{args:?} {vars:?}:\n{stdout}");
			}
		}
	}
}
