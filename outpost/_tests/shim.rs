use std::path::{Path, PathBuf};

use crate::_fixtures::{_toml_path, Fixture, OP};

#[cfg(not(windows))]
const SHIM_SCRIPT: &str = "#!/bin/sh\nexec op exec -- \"${0##*/}\" \"$@\"\n";

#[test]
fn rejects_binaries_duplicated_within_and_across_tools() {
	let name = if cfg!(windows) { "tool.exe" } else { "tool" };
	let single = r#"
version = 1

[[tool]]
backend = "github"
api_url = ""
full_name = "a/repo"
lane = ""
requested = "1"
tag_name = "v1.0.0"
"#;
	let pair = r#"
version = 1

[[tool]]
backend = "github"
api_url = ""
full_name = "a/repo"
lane = ""
requested = "1"
tag_name = "v1.0.0"

[[tool]]
backend = "github"
api_url = ""
full_name = "b/repo"
lane = ""
requested = "1"
tag_name = "v1.0.0"
"#;
	// two binaries for one name in a single tool
	let fixture = Fixture::new("").with_lock(single);
	fixture.script("github_a_repo/1.0.0", name, 7);
	fixture.script("github_a_repo/1.0.0", &format!("nested/{name}"), 7);
	let output = fixture.run(OP, &["shim"], &[]);
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(!output.status.success(), "{stderr}");
	assert!(stderr.contains("conflicting binaries, cannot generate shims:"), "{stderr}");
	let normalized = stderr.replace('\\', "/");
	assert!(normalized.contains(&format!("github_a_repo/1.0.0/{name}")), "{stderr}");
	assert!(normalized.contains(&format!("github_a_repo/1.0.0/nested/{name}")), "{stderr}");
	assert!(!fixture.config_dir.join("shims").join(name).exists());
	let state = fixture.state();
	assert!(!state.contains("shims"), "{state}");
	// the same name from two tools
	let fixture = Fixture::new("").with_lock(pair);
	fixture.script("github_a_repo/1.0.0", name, 7);
	fixture.script("github_b_repo/1.0.0", name, 7);
	let output = fixture.run(OP, &["shim"], &[]);
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(!output.status.success(), "{stderr}");
	assert!(stderr.contains("conflicting binaries, cannot generate shims:"), "{stderr}");
	let normalized = stderr.replace('\\', "/");
	assert!(normalized.contains(&format!("github_a_repo/1.0.0/{name}")), "{stderr}");
	assert!(normalized.contains(&format!("github_b_repo/1.0.0/{name}")), "{stderr}");
	assert!(!fixture.config_dir.join("shims").join(name).exists());
	let state = fixture.state();
	assert!(!state.contains("shims"), "{state}");
	// a duplicate within one tool plus another tool providing the same name
	let fixture = Fixture::new("").with_lock(pair);
	fixture.script("github_a_repo/1.0.0", name, 7);
	fixture.script("github_a_repo/1.0.0", &format!("nested/{name}"), 7);
	fixture.script("github_b_repo/1.0.0", name, 7);
	let output = fixture.run(OP, &["shim"], &[]);
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(!output.status.success(), "{stderr}");
	assert!(stderr.contains("conflicting binaries, cannot generate shims:"), "{stderr}");
	let normalized = stderr.replace('\\', "/");
	assert!(normalized.contains(&format!("github_a_repo/1.0.0/{name}")), "{stderr}");
	assert!(normalized.contains(&format!("github_a_repo/1.0.0/nested/{name}")), "{stderr}");
	assert!(normalized.contains(&format!("github_b_repo/1.0.0/{name}")), "{stderr}");
	assert!(!fixture.config_dir.join("shims").join(name).exists());
	let state = fixture.state();
	assert!(!state.contains("shims"), "{state}");
}

mod pypi {
	use indoc::indoc;

	use super::*;

	pub(super) fn _pypi_fixture(config: &str) -> Fixture {
		let lock = indoc! {r#"
		version = 1

		[[tool]]
		backend = "pypi"
		git = ""
		index = ""
		name = "my-tool"
		extras = []
		requested = "1"
		version = "1.0.0"
		python_version = "3.14"

		[tool.pypi_packages]
		"my-tool==1.0.0" = ["sha256:aa"]
		"#};
		let fixture = Fixture::new(config).with_lock(lock);
		let install_path = "pypi_my_tool/1.0.0_557ceb13";
		let (parents, bin, extension, site_packages) = if cfg!(windows) {
			("../..", "Scripts", ".exe", "Lib/site-packages")
		} else {
			("../../..", "bin", "", "lib/python3.14/site-packages")
		};
		for name in ["tool", "dependency", "python"] {
			fixture.script(install_path, &format!("{bin}/{name}{extension}"), 7);
		}
		let site_packages = fixture.config_dir.join("tools").join(install_path).join(site_packages);
		for (dist_info, command) in [("my_tool-1.0.0.dist-info", "tool"), ("my_dependency-1.0.0.dist-info", "dependency")] {
			let dist_info = site_packages.join(dist_info);
			std::fs::create_dir_all(&dist_info).unwrap();
			std::fs::write(dist_info.join("RECORD"), format!("{parents}/{bin}/{command}{extension},sha256=aa,7\n")).unwrap();
		}
		fixture
	}

	#[test]
	fn creates_shims_only_for_tool_binaries() {
		let fixture = _pypi_fixture("");
		let extension = if cfg!(windows) { ".exe" } else { "" };
		let output = fixture.run(OP, &["shim"], &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		let shims = std::fs::read_dir(fixture.config_dir.join("shims")).unwrap();
		let names: Vec<_> = shims.map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
		assert_eq!(names, vec![format!("tool{extension}")]);
	}
}

mod index_binaries {
	use indoc::{formatdoc, indoc};

	use super::*;
	use crate::_fixtures::_binary;

	const LOCK: &str = indoc! {r#"
	version = 1

	[[tool]]
	backend = "github"
	api_url = ""
	full_name = "a/repo"
	lane = ""
	requested = "1"
	tag_name = "v1.0.0"
	"#};

	#[test]
	fn indexes_tools_pinned_by_a_lock() {
		let lock = indoc! {r#"
		version = 1

		[[tool]]
		backend = "github"
		api_url = ""
		full_name = "a/repo"
		lane = ""
		requested = "1"
		tag_name = "v1.0.0"

		[[tool]]
		backend = "github"
		api_url = ""
		full_name = "a/repo"
		lane = "cli/"
		requested = "1"
		tag_name = "cli/v1.0.0"
		"#};
		let fixture = Fixture::new("").with_lock(lock);
		let name = if cfg!(windows) { "tool.exe" } else { "tool" };
		let other = if cfg!(windows) { "other.exe" } else { "other" };
		fixture.script("github_a_repo/1.0.0", name, 7);
		fixture.script("github_a_repo/cli_v1.0.0", other, 7);
		let output = fixture.run(OP, &["shim"], &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		let state = fixture.state();
		let install_path = _toml_path(&PathBuf::from("github_a_repo").join("1.0.0"));
		let cli_install_path = _toml_path(&PathBuf::from("github_a_repo").join("cli_v1.0.0"));
		let expected = formatdoc! {r#"
		version = 1
		registered_paths = []

		[binaries.{install_path}]
		search_paths = [""]
		binaries = ["{name}"]

		[binaries.{cli_install_path}]
		search_paths = [""]
		binaries = ["{other}"]

		[[shims.other]]
		backend = "github"
		api_url = ""
		full_name = "a/repo"
		lane = "cli/"
		requested = "1"
		install_path = {cli_install_path}
		binary = "{other}"

		[[shims.tool]]
		backend = "github"
		api_url = ""
		full_name = "a/repo"
		lane = ""
		requested = "1"
		install_path = {install_path}
		binary = "{name}"
		"#};
		assert_eq!(state, expected);
		let shim = fixture.config_dir.join("shims").join(name);
		assert!(shim.exists());
		let other_shim = fixture.config_dir.join("shims").join(other);
		assert!(other_shim.exists());
		#[cfg(not(windows))]
		{
			use std::os::unix::fs::PermissionsExt;
			assert_eq!(std::fs::metadata(&shim).unwrap().permissions().mode() & 0o111, 0o111);
			assert_eq!(std::fs::read_to_string(&shim).unwrap(), SHIM_SCRIPT);
			assert_eq!(std::fs::read_to_string(&other_shim).unwrap(), SHIM_SCRIPT);
		}
	}

	#[test]
	fn indexes_tools_pinned_by_several_locks_once() {
		// the dev lock pins the same tool as the base lock
		let fixture = Fixture::new("").with_lock(LOCK).with_env("dev", "").with_env_lock("dev", LOCK);
		let name = if cfg!(windows) { "tool.exe" } else { "tool" };
		fixture.script("github_a_repo/1.0.0", name, 7);
		let output = fixture.run(OP, &["shim"], &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		let state = fixture.state();
		let install_path = _toml_path(&PathBuf::from("github_a_repo").join("1.0.0"));
		let expected = formatdoc! {r#"
		version = 1
		registered_paths = []

		[binaries.{install_path}]
		search_paths = [""]
		binaries = ["{name}"]

		[[shims.tool]]
		backend = "github"
		api_url = ""
		full_name = "a/repo"
		lane = ""
		requested = "1"
		install_path = {install_path}
		binary = "{name}"
		"#};
		assert_eq!(state, expected);
	}

	#[test]
	fn indexes_files_listed_in_a_lock() {
		let (tool, toolx, other) = (_binary("tool"), _binary("toolx"), _binary("other"));
		let lock = formatdoc! {r#"
		version = 1

		[[tool]]
		backend = "aqua"
		name = "owner/tool"
		requested = "latest"
		version = "v1.0.0"

		[[tool.asset]]
		targets = [
		 "x86_64-linux-gnu",
		 "aarch64-linux-gnu",
		 "x86_64-linux-musl",
		 "aarch64-linux-musl",
		 "x86_64-macos",
		 "aarch64-macos",
		 "x86_64-windows-msvc",
		 "aarch64-windows-msvc",
		]
		url = "https://example.com/tool.tar.gz"
		format = "tar_gz"
		integrity = ""

		[tool.asset.files]
		tool = "tool-1.0.0/bin/{tool}"
		toolx = "tool-1.0.0/bin/{tool}"
		"#};
		let fixture = Fixture::new("").with_lock(&lock);
		fixture.script("aqua_owner_tool/1.0.0", &format!("tool-1.0.0/bin/{tool}"), 7);
		fixture.script("aqua_owner_tool/1.0.0", &format!("tool-1.0.0/bin/{toolx}"), 7);
		fixture.script("aqua_owner_tool/1.0.0", &other, 7); // not in the lock so it gets no shim
		let output = fixture.run(OP, &["shim"], &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		let shims = std::fs::read_dir(fixture.config_dir.join("shims")).unwrap();
		let mut names: Vec<_> = shims.map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
		names.sort();
		let extension = if cfg!(windows) { ".exe" } else { "" };
		assert_eq!(names, [format!("tool{extension}"), format!("toolx{extension}")]);
	}

	#[test]
	fn skips_tools_without_install_dirs() {
		let lock = indoc! {r#"
		version = 1

		[[tool]]
		backend = "github"
		api_url = ""
		full_name = "a/repo"
		lane = ""
		requested = "1"
		tag_name = "v1.0.0"

		[[tool]]
		backend = "github"
		api_url = ""
		full_name = "b/repo"
		lane = ""
		requested = "1"
		tag_name = "v1.0.0"
		"#};
		let fixture = Fixture::new("").with_lock(lock);
		let name = if cfg!(windows) { "tool.exe" } else { "tool" };
		fixture.script("github_a_repo/1.0.0", name, 7);
		let output = fixture.run(OP, &["shim"], &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		let state = fixture.state();
		let install_path = _toml_path(&PathBuf::from("github_a_repo").join("1.0.0"));
		let expected = formatdoc! {r#"
		version = 1
		registered_paths = []

		[binaries.{install_path}]
		search_paths = [""]
		binaries = ["{name}"]

		[[shims.tool]]
		backend = "github"
		api_url = ""
		full_name = "a/repo"
		lane = ""
		requested = "1"
		install_path = {install_path}
		binary = "{name}"
		"#};
		assert_eq!(state, expected);
		let shim = fixture.config_dir.join("shims").join(name);
		assert!(shim.exists());
		#[cfg(not(windows))]
		{
			use std::os::unix::fs::PermissionsExt;
			assert_eq!(std::fs::metadata(&shim).unwrap().permissions().mode() & 0o111, 0o111);
		}
	}

	#[test]
	fn keeps_stale_binary_indexes() {
		let initial = indoc! {r#"
		version = 1

		[binaries."stale/1"]
		search_paths = [""]
		binaries = ["old"]
		"#};
		let fixture = Fixture::new("").with_lock(LOCK).with_state(initial);
		let name = if cfg!(windows) { "tool.exe" } else { "tool" };
		fixture.script("github_a_repo/1.0.0", name, 7);
		let output = fixture.run(OP, &["shim"], &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		let state = fixture.state();
		let install_path = _toml_path(&PathBuf::from("github_a_repo").join("1.0.0"));
		let expected = formatdoc! {r#"
		version = 1
		registered_paths = []

		[binaries.{install_path}]
		search_paths = [""]
		binaries = ["{name}"]

		[binaries."stale/1"]
		search_paths = [""]
		binaries = ["old"]

		[[shims.tool]]
		backend = "github"
		api_url = ""
		full_name = "a/repo"
		lane = ""
		requested = "1"
		install_path = {install_path}
		binary = "{name}"
		"#};
		// reindexing only adds or overwrites binaries entries so the stale entry stays
		assert_eq!(state, expected);
		let shim = fixture.config_dir.join("shims").join(name);
		assert!(shim.exists());
		#[cfg(not(windows))]
		{
			use std::os::unix::fs::PermissionsExt;
			assert_eq!(std::fs::metadata(&shim).unwrap().permissions().mode() & 0o111, 0o111);
		}
	}
}

mod force {
	use indoc::indoc;

	use super::*;

	const LOCK: &str = indoc! {r#"
	version = 1

	[[tool]]
	backend = "github"
	api_url = ""
	full_name = "a/repo"
	lane = ""
	requested = "1"
	tag_name = "v1.0.0"
	"#};

	#[test]
	fn recreates_all_shims() {
		let fixture = Fixture::new("").with_lock(LOCK);
		let name = if cfg!(windows) { "tool.exe" } else { "tool" };
		fixture.script("github_a_repo/1.0.0", name, 7);
		let output = fixture.run(OP, &["shim"], &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		// without --force, files not in the lock are not touched
		let shims = fixture.config_dir.join("shims");
		let extra = shims.join(if cfg!(windows) { "extra.exe" } else { "extra" });
		std::fs::write(&extra, b"junk").unwrap();
		let output = fixture.run(OP, &["shim"], &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		assert!(extra.exists());
		// --force clears the directory before regenerating
		let output = fixture.run(OP, &["shim", "--force"], &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		assert!(!extra.exists());
		assert!(shims.join(name).exists());
	}

	#[cfg(windows)]
	#[test]
	fn rejects_in_use_shims() {
		use std::os::windows::fs::OpenOptionsExt;

		let fixture = Fixture::new("").with_lock(LOCK);
		fixture.script("github_a_repo/1.0.0", "tool.exe", 7);
		let output = fixture.run(OP, &["shim"], &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		// hold the shim open so purge sees it as in use
		let shims = fixture.config_dir.join("shims");
		let shim = shims.join("tool.exe");
		let extra = shims.join("extra.exe");
		std::fs::write(&extra, b"junk").unwrap();
		let _held = std::fs::OpenOptions::new().read(true).share_mode(1).open(&shim).unwrap();
		let output = fixture.run(OP, &["shim", "--force"], &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(!output.status.success());
		assert!(stderr.contains("cannot regenerate shims, in use:"), "{stderr}");
		assert!(shim.exists());
		assert!(extra.exists());
	}
}

mod search_paths {
	use indoc::{formatdoc, indoc};

	use super::*;

	const LOCK: &str = indoc! {r#"
	version = 1

	[[tool]]
	backend = "github"
	api_url = ""
	full_name = "a/repo"
	lane = ""
	requested = "1"
	tag_name = "v1.0.0"
	"#};

	#[test]
	fn shims_only_under_search_paths() {
		let (binary, hidden) = if cfg!(windows) { ("tool.cmd", "hidden.cmd") } else { ("tool", "hidden") };
		let (tool_shim, hidden_shim) = if cfg!(windows) { ("tool.exe", "hidden.exe") } else { ("tool", "hidden") };
		let config = indoc! {r#"
		[tools]
		"github:a/repo" = { version = "1", search_paths = ["app/bin"] }
		"#};
		let fixture = Fixture::new(config).with_lock(LOCK);
		fixture.script("github_a_repo/1.0.0", hidden, 7);
		fixture.script("github_a_repo/1.0.0", &format!("app/bin/{binary}"), 7);
		let output = fixture.run(OP, &["shim"], &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		let shims = fixture.config_dir.join("shims");
		assert!(shims.join(tool_shim).exists());
		assert!(!shims.join(hidden_shim).exists());
		let state = fixture.state();
		let install_path = _toml_path(&PathBuf::from("github_a_repo").join("1.0.0"));
		let search_path_toml = _toml_path(&Path::new("app").join("bin"));
		let binary_toml = _toml_path(&Path::new("app").join("bin").join(binary));
		let expected = formatdoc! {r#"
		version = 1
		registered_paths = []

		[binaries.{install_path}]
		search_paths = [{search_path_toml}]
		binaries = [{binary_toml}]

		[[shims.tool]]
		backend = "github"
		api_url = ""
		full_name = "a/repo"
		lane = ""
		requested = "1"
		install_path = {install_path}
		binary = {binary_toml}
		"#};
		assert_eq!(state, expected);
		// the shim runs the binary found under the search path
		let op_dir = Path::new(OP).parent().unwrap().to_str().unwrap();
		let output = fixture.run(shims.join(tool_shim), &["one", "two"], &[("PATH", op_dir)]);
		let stdout = String::from_utf8(output.stdout).unwrap();
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert_eq!(output.status.code(), Some(7), "{stderr}");
		assert!(stdout.contains("one two"), "{stdout}");
	}

	#[test]
	fn shims_the_root_with_a_dot() {
		let (binary, hidden) = if cfg!(windows) { ("tool.cmd", "hidden.cmd") } else { ("tool", "hidden") };
		let (tool_shim, hidden_shim) = if cfg!(windows) { ("tool.exe", "hidden.exe") } else { ("tool", "hidden") };
		let config = indoc! {r#"
		[tools]
		"github:a/repo" = { version = "1", search_paths = [".", "app/bin"] }
		"#};
		let fixture = Fixture::new(config).with_lock(LOCK);
		fixture.script("github_a_repo/1.0.0", hidden, 7);
		fixture.script("github_a_repo/1.0.0", &format!("app/bin/{binary}"), 7);
		let output = fixture.run(OP, &["shim"], &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		let shims = fixture.config_dir.join("shims");
		assert!(shims.join(tool_shim).exists());
		assert!(shims.join(hidden_shim).exists());
		let state = fixture.state();
		let install_path = _toml_path(&PathBuf::from("github_a_repo").join("1.0.0"));
		let search_path_toml = _toml_path(&Path::new("app").join("bin"));
		let binary_toml = _toml_path(&Path::new("app").join("bin").join(binary));
		let expected = formatdoc! {r#"
		version = 1
		registered_paths = []

		[binaries.{install_path}]
		search_paths = [
		 "",
		 {search_path_toml},
		]
		binaries = [
		 "{hidden}",
		 {binary_toml},
		]

		[[shims.hidden]]
		backend = "github"
		api_url = ""
		full_name = "a/repo"
		lane = ""
		requested = "1"
		install_path = {install_path}
		binary = "{hidden}"

		[[shims.tool]]
		backend = "github"
		api_url = ""
		full_name = "a/repo"
		lane = ""
		requested = "1"
		install_path = {install_path}
		binary = {binary_toml}
		"#};
		assert_eq!(state, expected);
	}
}

mod expose {
	use indoc::{formatdoc, indoc};

	use super::pypi::_pypi_fixture;
	use super::*;

	const LOCK: &str = indoc! {r#"
	version = 1

	[[tool]]
	backend = "github"
	api_url = ""
	full_name = "a/repo"
	lane = ""
	requested = "1"
	tag_name = "v1.0.0"
	"#};

	#[cfg(windows)]
	const INDEXED_STATE: &str = indoc! {r#"
	version = 1
	registered_paths = []

	[binaries.'github_a_repo\1.0.0']
	search_paths = [""]
	expose = [
	 "missing*",
	 "tool.exe",
	]
	binaries = ["tool.exe"]

	[[shims.tool]]
	backend = "github"
	api_url = ""
	full_name = "a/repo"
	lane = ""
	requested = "1"
	install_path = 'github_a_repo\1.0.0'
	binary = "tool.exe"
	"#};
	#[cfg(not(windows))]
	const INDEXED_STATE: &str = indoc! {r#"
	version = 1
	registered_paths = []

	[binaries."github_a_repo/1.0.0"]
	search_paths = [""]
	expose = [
	 "missing*",
	 "tool",
	]
	binaries = ["tool"]

	[[shims.tool]]
	backend = "github"
	api_url = ""
	full_name = "a/repo"
	lane = ""
	requested = "1"
	install_path = "github_a_repo/1.0.0"
	binary = "tool"
	"#};

	#[test]
	fn exposes_only_listed_binaries_for_github() {
		let name = if cfg!(windows) { "tool.exe" } else { "tool" };
		let hidden = if cfg!(windows) { "hidden.exe" } else { "hidden" };
		let config = formatdoc! {r#"
		[tools]
		"github:a/repo" = {{ version = "1", expose = ["{name}", "missing*"] }}
		"#};
		let fixture = Fixture::new(&config).with_lock(LOCK);
		fixture.script("github_a_repo/1.0.0", name, 7);
		fixture.script("github_a_repo/1.0.0", hidden, 7);
		let output = fixture.run(OP, &["shim"], &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		assert!(stderr.contains("warning: no binary matches 'missing*' in github:a/repo@1"), "{stderr}");
		assert!(stderr.contains("from ") && stderr.contains("outpost.toml"), "{stderr}");
		let state = fixture.state();
		assert_eq!(state, INDEXED_STATE);
		let shims = fixture.config_dir.join("shims");
		assert!(shims.join(name).exists());
		assert!(!shims.join(hidden).exists());
	}

	#[test]
	fn exposes_listed_binaries_after_narrowing_for_github() {
		let initial = indoc! {r#"
		[tools]
		"github:a/repo" = "1"
		"#};
		let fixture = Fixture::new(initial).with_lock(LOCK);
		let name = if cfg!(windows) { "tool.exe" } else { "tool" };
		let hidden = if cfg!(windows) { "hidden.exe" } else { "hidden" };
		fixture.script("github_a_repo/1.0.0", name, 7);
		fixture.script("github_a_repo/1.0.0", hidden, 7);
		let output = fixture.run(OP, &["shim"], &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		let shims = fixture.config_dir.join("shims");
		assert!(shims.join(name).exists());
		assert!(shims.join(hidden).exists());
		// narrowing the list drops the binary from the next reindex
		let config = formatdoc! {r#"
		[tools]
		"github:a/repo" = {{ version = "1", expose = ["{name}", "missing*"] }}
		"#};
		std::fs::write(fixture.config_dir.join("outpost.toml"), &config).unwrap();
		let output = fixture.run(OP, &["shim"], &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		let state = fixture.state();
		assert_eq!(state, INDEXED_STATE);
		assert!(shims.join(name).exists());
	}

	#[test]
	fn exposes_binaries_of_listed_packages_for_pypi() {
		let config = indoc! {r#"
		[tools]
		"pypi:my-tool" = { version = "1", expose = ["my.dependency", "missing"] }
		"#};
		let fixture = _pypi_fixture(config);
		let extension = if cfg!(windows) { ".exe" } else { "" };
		let output = fixture.run(OP, &["shim"], &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		assert!(stderr.contains("warning: no binary comes from 'missing' in pypi:my-tool@1"), "{stderr}");
		let shims = std::fs::read_dir(fixture.config_dir.join("shims")).unwrap();
		let mut names: Vec<_> = shims.map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
		names.sort();
		assert_eq!(names, vec![format!("dependency{extension}"), format!("tool{extension}")]);
	}
}

mod rename_shims {
	use indoc::{formatdoc, indoc};

	use super::*;

	const LOCK: &str = indoc! {r#"
	version = 1

	[[tool]]
	backend = "github"
	api_url = ""
	full_name = "a/repo"
	lane = ""
	requested = "1"
	tag_name = "v1.0.0"
	"#};

	#[test]
	fn renames_shims() {
		let binary = if cfg!(windows) { "tool.cmd" } else { "tool" };
		let original = if cfg!(windows) { "tool.exe" } else { "tool" };
		let renamed = if cfg!(windows) { "renamed.exe" } else { "renamed" };
		let config = formatdoc! {r#"
		[tools]
		"github:a/repo" = {{ version = "1", rename_shims = {{ "{binary}" = "renamed" }} }}
		"#};
		let fixture = Fixture::new(&config).with_lock(LOCK);
		fixture.script("github_a_repo/1.0.0", binary, 7);
		let output = fixture.run(OP, &["shim"], &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		let shims = fixture.config_dir.join("shims");
		assert!(shims.join(renamed).exists());
		assert!(!shims.join(original).exists());
		// the shim resolves the binary from the invoked name
		#[cfg(not(windows))]
		assert_eq!(std::fs::read_to_string(shims.join(renamed)).unwrap(), SHIM_SCRIPT);
		let op_dir = Path::new(OP).parent().unwrap().to_str().unwrap();
		let output = fixture.run(shims.join(renamed), &["one", "two"], &[("PATH", op_dir)]);
		let stdout = String::from_utf8(output.stdout).unwrap();
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert_eq!(output.status.code(), Some(7), "{stderr}");
		assert!(stdout.contains("one two"), "{stdout}");
		let state = fixture.state();
		let install_path = _toml_path(&PathBuf::from("github_a_repo").join("1.0.0"));
		let expected = formatdoc! {r#"
		version = 1
		registered_paths = []

		[binaries.{install_path}]
		search_paths = [""]
		binaries = ["{binary}"]

		[[shims.renamed]]
		backend = "github"
		api_url = ""
		full_name = "a/repo"
		lane = ""
		requested = "1"
		install_path = {install_path}
		binary = "{binary}"
		"#};
		assert_eq!(state, expected);
	}

	#[test]
	fn exposes_and_renames_aqua_commands() {
		let binary = if cfg!(windows) { "tool.exe" } else { "tool" };
		let helper = if cfg!(windows) { "helper.exe" } else { "helper" };
		let renamed = if cfg!(windows) { "renamed.exe" } else { "renamed" };
		let config = indoc! {r#"
		[tools]
		"aqua:owner/tool" = { version = "latest", expose = ["tool"], rename_shims = { "tool" = "renamed" } }
		"#};
		let lock = formatdoc! {r#"
		version = 1

		[[tool]]
		backend = "aqua"
		name = "owner/tool"
		requested = "latest"
		version = "v1.0.0"

		[[tool.asset]]
		targets = [
		 "x86_64-linux-gnu",
		 "aarch64-linux-gnu",
		 "x86_64-linux-musl",
		 "aarch64-linux-musl",
		 "x86_64-macos",
		 "aarch64-macos",
		 "x86_64-windows-msvc",
		 "aarch64-windows-msvc",
		]
		url = "https://example.com/tool.tar.gz"
		format = "tar_gz"
		integrity = ""

		[tool.asset.files]
		helper = "bin/{helper}"
		tool = "bin/{binary}"
		"#};
		let fixture = Fixture::new(config).with_lock(&lock);
		fixture.script("aqua_owner_tool/1.0.0", &format!("bin/{binary}"), 7);
		fixture.script("aqua_owner_tool/1.0.0", &format!("bin/{helper}"), 7);
		let output = fixture.run(OP, &["shim"], &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		// both patterns match the command name tool, not the file path bin/tool
		let shims = std::fs::read_dir(fixture.config_dir.join("shims")).unwrap();
		let names: Vec<_> = shims.map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
		assert_eq!(names, [renamed]);
	}

	#[test]
	fn renames_duplicated_binaries_apart() {
		let binary = if cfg!(windows) { "tool.cmd" } else { "tool" };
		let nested = format!("nested/{binary}");
		let config = formatdoc! {r#"
		[tools]
		"github:a/repo" = {{ version = "1", rename_shims = {{ "{binary}" = "top", "{nested}" = "deep" }} }}
		"#};
		let fixture = Fixture::new(&config).with_lock(LOCK);
		fixture.script("github_a_repo/1.0.0", binary, 7);
		fixture.script("github_a_repo/1.0.0", &nested, 7);
		let output = fixture.run(OP, &["shim"], &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		let shims = fixture.config_dir.join("shims");
		let (top, deep) = if cfg!(windows) { ("top.exe", "deep.exe") } else { ("top", "deep") };
		assert!(shims.join(top).exists());
		assert!(shims.join(deep).exists());
		let state = fixture.state();
		let install_path = _toml_path(&PathBuf::from("github_a_repo").join("1.0.0"));
		let nested_toml = _toml_path(&Path::new("nested").join(binary));
		let expected = formatdoc! {r#"
		version = 1
		registered_paths = []

		[binaries.{install_path}]
		search_paths = [""]
		binaries = [
		 "{binary}",
		 {nested_toml},
		]

		[[shims.deep]]
		backend = "github"
		api_url = ""
		full_name = "a/repo"
		lane = ""
		requested = "1"
		install_path = {install_path}
		binary = {nested_toml}

		[[shims.top]]
		backend = "github"
		api_url = ""
		full_name = "a/repo"
		lane = ""
		requested = "1"
		install_path = {install_path}
		binary = "{binary}"
		"#};
		assert_eq!(state, expected);
		// both shims resolve their binary from the invoked name
		#[cfg(not(windows))]
		{
			assert_eq!(std::fs::read_to_string(shims.join(top)).unwrap(), SHIM_SCRIPT);
			assert_eq!(std::fs::read_to_string(shims.join(deep)).unwrap(), SHIM_SCRIPT);
		}
		let op_dir = Path::new(OP).parent().unwrap().to_str().unwrap();
		for shim in [top, deep] {
			let output = fixture.run(shims.join(shim), &["nested", "args"], &[("PATH", op_dir)]);
			let stdout = String::from_utf8(output.stdout).unwrap();
			let stderr = String::from_utf8(output.stderr).unwrap();
			assert_eq!(output.status.code(), Some(7), "{shim}:\n{stderr}");
			assert!(stdout.contains("nested args"), "{shim}:\n{stdout}");
		}
	}

	#[test]
	fn rejects_conflicting_renames() {
		let name = if cfg!(windows) { "tool.exe" } else { "tool" };
		let config = formatdoc! {r#"
		[tools]
		"github:a/repo" = {{ version = "1", rename_shims = {{ "{name}" = "one", "**" = "two" }} }}
		"#};
		let fixture = Fixture::new(&config).with_lock(LOCK);
		fixture.script("github_a_repo/1.0.0", name, 7);
		let output = fixture.run(OP, &["shim"], &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(!output.status.success(), "{stderr}");
		assert!(stderr.contains("conflicting rename for '"), "{stderr}");
	}
}
