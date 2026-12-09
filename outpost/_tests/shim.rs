use std::path::{Path, PathBuf};
use std::process::{Command, Output};

#[cfg(not(windows))]
const SHIM_SCRIPT: &str = "#!/bin/sh\nexec op exec --shim -- \"${0##*/}\" \"$@\"\n";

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

	fn script(&self, install_path: &str, binary: &str) {
		let path = self.config_dir.join("tools").join(install_path).join(binary);
		std::fs::create_dir_all(path.parent().unwrap()).unwrap();
		#[cfg(unix)]
		{
			use std::os::unix::fs::PermissionsExt;
			std::fs::write(&path, "#!/bin/sh\necho \"$@\"\nexit 7\n").unwrap();
			std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
		}
		#[cfg(windows)]
		std::fs::write(&path, "@echo off\r\necho %*\r\nexit /b 7\r\n").unwrap();
	}

	fn run(&self, cwd: &Path, args: &[&str]) -> Output {
		let mut command = Command::new(env!("CARGO_BIN_EXE_op"));
		command.arg("shim").args(args).current_dir(cwd).env_clear();
		#[cfg(windows)]
		if let Some(value) = std::env::var_os("SystemRoot") {
			command.env("SystemRoot", value);
		}
		// coverage runs write profiles to the path this names
		if let Some(value) = std::env::var_os("LLVM_PROFILE_FILE") {
			command.env("LLVM_PROFILE_FILE", value);
		}
		command.env("OUTPOST_CONFIG_DIR", &self.config_dir).env("OUTPOST_DATA_DIR", &self.config_dir);
		command.output().unwrap()
	}

	fn run_shim(&self, cwd: &Path, shim: &Path, args: &[&str]) -> Output {
		let mut command = Command::new(shim);
		command.args(args).current_dir(cwd).env_clear();
		#[cfg(windows)]
		if let Some(value) = std::env::var_os("SystemRoot") {
			command.env("SystemRoot", value);
		}
		// coverage runs write profiles to the path this names
		if let Some(value) = std::env::var_os("LLVM_PROFILE_FILE") {
			command.env("LLVM_PROFILE_FILE", value);
		}
		command.env("OUTPOST_CONFIG_DIR", &self.config_dir).env("OUTPOST_DATA_DIR", &self.config_dir);
		command.env("PATH", Path::new(env!("CARGO_BIN_EXE_op")).parent().unwrap());
		command.output().unwrap()
	}
}

// windows paths hold backslashes so toml writes them as literal strings
fn _toml_path(path: &Path) -> String {
	let path = path.display().to_string();
	if path.contains('\\') { format!("'{path}'") } else { format!("\"{path}\"") }
}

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
	let fixture = Fixture::new("", single);
	fixture.script("github_a_repo/1.0.0", name);
	fixture.script("github_a_repo/1.0.0", &format!("nested/{name}"));
	let output = fixture.run(&fixture.config_dir, &[]);
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(!output.status.success(), "{stderr}");
	assert!(stderr.contains("conflicting binaries, cannot generate shims:"), "{stderr}");
	let normalized = stderr.replace('\\', "/");
	assert!(normalized.contains(&format!("github_a_repo/1.0.0/{name}")), "{stderr}");
	assert!(normalized.contains(&format!("github_a_repo/1.0.0/nested/{name}")), "{stderr}");
	assert!(!fixture.config_dir.join("shims").join(name).exists());
	let state = std::fs::read_to_string(fixture.config_dir.join("state.toml")).unwrap();
	assert!(!state.contains("shims"), "{state}");
	// the same name from two tools
	let fixture = Fixture::new("", pair);
	fixture.script("github_a_repo/1.0.0", name);
	fixture.script("github_b_repo/1.0.0", name);
	let output = fixture.run(&fixture.config_dir, &[]);
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(!output.status.success(), "{stderr}");
	assert!(stderr.contains("conflicting binaries, cannot generate shims:"), "{stderr}");
	let normalized = stderr.replace('\\', "/");
	assert!(normalized.contains(&format!("github_a_repo/1.0.0/{name}")), "{stderr}");
	assert!(normalized.contains(&format!("github_b_repo/1.0.0/{name}")), "{stderr}");
	assert!(!fixture.config_dir.join("shims").join(name).exists());
	let state = std::fs::read_to_string(fixture.config_dir.join("state.toml")).unwrap();
	assert!(!state.contains("shims"), "{state}");
	// a duplicate within one tool plus another tool providing the same name
	let fixture = Fixture::new("", pair);
	fixture.script("github_a_repo/1.0.0", name);
	fixture.script("github_a_repo/1.0.0", &format!("nested/{name}"));
	fixture.script("github_b_repo/1.0.0", name);
	let output = fixture.run(&fixture.config_dir, &[]);
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(!output.status.success(), "{stderr}");
	assert!(stderr.contains("conflicting binaries, cannot generate shims:"), "{stderr}");
	let normalized = stderr.replace('\\', "/");
	assert!(normalized.contains(&format!("github_a_repo/1.0.0/{name}")), "{stderr}");
	assert!(normalized.contains(&format!("github_a_repo/1.0.0/nested/{name}")), "{stderr}");
	assert!(normalized.contains(&format!("github_b_repo/1.0.0/{name}")), "{stderr}");
	assert!(!fixture.config_dir.join("shims").join(name).exists());
	let state = std::fs::read_to_string(fixture.config_dir.join("state.toml")).unwrap();
	assert!(!state.contains("shims"), "{state}");
}

mod index_binaries {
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
		let fixture = Fixture::new("", lock);
		let name = if cfg!(windows) { "tool.exe" } else { "tool" };
		let other = if cfg!(windows) { "other.exe" } else { "other" };
		fixture.script("github_a_repo/1.0.0", name);
		fixture.script("github_a_repo/cli_v1.0.0", other);
		let output = fixture.run(&fixture.config_dir, &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		let state = std::fs::read_to_string(fixture.config_dir.join("state.toml")).unwrap();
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
		let fixture = Fixture::new("", lock);
		let name = if cfg!(windows) { "tool.exe" } else { "tool" };
		fixture.script("github_a_repo/1.0.0", name);
		let output = fixture.run(&fixture.config_dir, &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		let state = std::fs::read_to_string(fixture.config_dir.join("state.toml")).unwrap();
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
		let fixture = Fixture::new("", LOCK);
		let name = if cfg!(windows) { "tool.exe" } else { "tool" };
		fixture.script("github_a_repo/1.0.0", name);
		let initial = indoc! {r#"
		version = 1

		[binaries."stale/1"]
		search_paths = [""]
		binaries = ["old"]
		"#};
		std::fs::write(fixture.config_dir.join("state.toml"), initial).unwrap();
		let output = fixture.run(&fixture.config_dir, &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		let state = std::fs::read_to_string(fixture.config_dir.join("state.toml")).unwrap();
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

	#[test]
	fn indexes_tools_pinned_by_several_locks_once() {
		let fixture = Fixture::new("", LOCK);
		// the dev lock pins the same tool as the base lock
		std::fs::write(fixture.config_dir.join("outpost.dev.toml"), "").unwrap();
		std::fs::write(fixture.config_dir.join("outpost.dev.lock"), LOCK).unwrap();
		let name = if cfg!(windows) { "tool.exe" } else { "tool" };
		fixture.script("github_a_repo/1.0.0", name);
		let output = fixture.run(&fixture.config_dir, &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		let state = std::fs::read_to_string(fixture.config_dir.join("state.toml")).unwrap();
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
		let fixture = Fixture::new("", LOCK);
		let name = if cfg!(windows) { "tool.exe" } else { "tool" };
		fixture.script("github_a_repo/1.0.0", name);
		let output = fixture.run(&fixture.config_dir, &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		// without --force, files not in the lock are not touched
		let shims = fixture.config_dir.join("shims");
		let extra = shims.join(if cfg!(windows) { "extra.exe" } else { "extra" });
		std::fs::write(&extra, b"junk").unwrap();
		let output = fixture.run(&fixture.config_dir, &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		assert!(extra.exists());
		// --force clears the directory before regenerating
		let output = fixture.run(&fixture.config_dir, &["--force"]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		assert!(!extra.exists());
		assert!(shims.join(name).exists());
	}

	#[cfg(windows)]
	#[test]
	fn rejects_in_use_shims() {
		use std::os::windows::fs::OpenOptionsExt;

		let fixture = Fixture::new("", LOCK);
		fixture.script("github_a_repo/1.0.0", "tool.exe");
		let output = fixture.run(&fixture.config_dir, &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		// hold the shim open so purge sees it as in use
		let shims = fixture.config_dir.join("shims");
		let shim = shims.join("tool.exe");
		let extra = shims.join("extra.exe");
		std::fs::write(&extra, b"junk").unwrap();
		let _held = std::fs::OpenOptions::new().read(true).share_mode(1).open(&shim).unwrap();
		let output = fixture.run(&fixture.config_dir, &["--force"]);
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
		let fixture = Fixture::new(config, LOCK);
		fixture.script("github_a_repo/1.0.0", hidden);
		fixture.script("github_a_repo/1.0.0", &format!("app/bin/{binary}"));
		let output = fixture.run(&fixture.config_dir, &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		let shims = fixture.config_dir.join("shims");
		assert!(shims.join(tool_shim).exists());
		assert!(!shims.join(hidden_shim).exists());
		let state = std::fs::read_to_string(fixture.config_dir.join("state.toml")).unwrap();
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
		let output = fixture.run_shim(&fixture.config_dir, &shims.join(tool_shim), &["one", "two"]);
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
		let fixture = Fixture::new(config, LOCK);
		fixture.script("github_a_repo/1.0.0", hidden);
		fixture.script("github_a_repo/1.0.0", &format!("app/bin/{binary}"));
		let output = fixture.run(&fixture.config_dir, &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		let shims = fixture.config_dir.join("shims");
		assert!(shims.join(tool_shim).exists());
		assert!(shims.join(hidden_shim).exists());
		let state = std::fs::read_to_string(fixture.config_dir.join("state.toml")).unwrap();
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

mod exposed {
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

	#[cfg(windows)]
	const INDEXED_STATE: &str = indoc! {r#"
	version = 1
	registered_paths = []

	[binaries.'github_a_repo\1.0.0']
	search_paths = [""]
	exposed = ["tool.exe"]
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
	exposed = ["tool"]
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
	fn exposes_only_listed_binaries() {
		let name = if cfg!(windows) { "tool.exe" } else { "tool" };
		let hidden = if cfg!(windows) { "hidden.exe" } else { "hidden" };
		let config = indoc! {r#"
		[tools]
		"github:a/repo" = { version = "1", exposed = ["{name}"] }
		"#}
		.replace("{name}", name);
		let fixture = Fixture::new(&config, LOCK);
		fixture.script("github_a_repo/1.0.0", name);
		fixture.script("github_a_repo/1.0.0", hidden);
		let output = fixture.run(&fixture.config_dir, &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		let state = std::fs::read_to_string(fixture.config_dir.join("state.toml")).unwrap();
		assert_eq!(state, INDEXED_STATE);
		let shims = fixture.config_dir.join("shims");
		assert!(shims.join(name).exists());
		assert!(!shims.join(hidden).exists());
	}

	#[test]
	fn exposes_listed_binaries_after_narrowing() {
		let initial = indoc! {r#"
		[tools]
		"github:a/repo" = "1"
		"#};
		let fixture = Fixture::new(initial, LOCK);
		let name = if cfg!(windows) { "tool.exe" } else { "tool" };
		let hidden = if cfg!(windows) { "hidden.exe" } else { "hidden" };
		fixture.script("github_a_repo/1.0.0", name);
		fixture.script("github_a_repo/1.0.0", hidden);
		let output = fixture.run(&fixture.config_dir, &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		let shims = fixture.config_dir.join("shims");
		assert!(shims.join(name).exists());
		assert!(shims.join(hidden).exists());
		// narrowing the list drops the binary from the next reindex
		let config = indoc! {r#"
		[tools]
		"github:a/repo" = { version = "1", exposed = ["{name}"] }
		"#}
		.replace("{name}", name);
		std::fs::write(fixture.config_dir.join("outpost.toml"), &config).unwrap();
		let output = fixture.run(&fixture.config_dir, &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		let state = std::fs::read_to_string(fixture.config_dir.join("state.toml")).unwrap();
		assert_eq!(state, INDEXED_STATE);
		assert!(shims.join(name).exists());
	}

	#[test]
	fn warns_when_a_pattern_matches_no_binary() {
		let name = if cfg!(windows) { "tool.exe" } else { "tool" };
		let config = formatdoc! {r#"
		[tools]
		"github:a/repo" = {{ version = "1", exposed = ["{name}", "missing*"] }}
		"#};
		let fixture = Fixture::new(&config, LOCK);
		fixture.script("github_a_repo/1.0.0", name);
		let output = fixture.run(&fixture.config_dir, &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		assert!(stderr.contains("warning: no binary matches 'missing*' in github:a/repo@1"), "{stderr}");
		assert!(stderr.contains("from ") && stderr.contains("outpost.toml"), "{stderr}");
		let shims = fixture.config_dir.join("shims");
		assert!(shims.join(name).exists());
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
		let fixture = Fixture::new(&config, LOCK);
		fixture.script("github_a_repo/1.0.0", binary);
		let output = fixture.run(&fixture.config_dir, &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		let shims = fixture.config_dir.join("shims");
		assert!(shims.join(renamed).exists());
		assert!(!shims.join(original).exists());
		// the shim resolves the binary from the invoked name
		#[cfg(not(windows))]
		assert_eq!(std::fs::read_to_string(shims.join(renamed)).unwrap(), SHIM_SCRIPT);
		let output = fixture.run_shim(&fixture.config_dir, &shims.join(renamed), &["one", "two"]);
		let stdout = String::from_utf8(output.stdout).unwrap();
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert_eq!(output.status.code(), Some(7), "{stderr}");
		assert!(stdout.contains("one two"), "{stdout}");
		let state = std::fs::read_to_string(fixture.config_dir.join("state.toml")).unwrap();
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
	fn renames_duplicated_binaries_apart() {
		let binary = if cfg!(windows) { "tool.cmd" } else { "tool" };
		let nested = format!("nested/{binary}");
		let config = formatdoc! {r#"
		[tools]
		"github:a/repo" = {{ version = "1", rename_shims = {{ "{binary}" = "top", "{nested}" = "deep" }} }}
		"#};
		let fixture = Fixture::new(&config, LOCK);
		fixture.script("github_a_repo/1.0.0", binary);
		fixture.script("github_a_repo/1.0.0", &nested);
		let output = fixture.run(&fixture.config_dir, &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		let shims = fixture.config_dir.join("shims");
		let (top, deep) = if cfg!(windows) { ("top.exe", "deep.exe") } else { ("top", "deep") };
		assert!(shims.join(top).exists());
		assert!(shims.join(deep).exists());
		let state = std::fs::read_to_string(fixture.config_dir.join("state.toml")).unwrap();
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
		for shim in [top, deep] {
			let output = fixture.run_shim(&fixture.config_dir, &shims.join(shim), &["nested", "args"]);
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
		let fixture = Fixture::new(&config, LOCK);
		fixture.script("github_a_repo/1.0.0", name);
		let output = fixture.run(&fixture.config_dir, &[]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(!output.status.success(), "{stderr}");
		assert!(stderr.contains("conflicting rename for '"), "{stderr}");
	}
}
