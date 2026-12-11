use indoc::{formatdoc, indoc};

use crate::_fixtures::{Fixture, OP};

const CONFIG: &str = indoc! {r#"
[tools]
"github:owner/repo" = "1.2.3"
"#};

const LOCK: &str = indoc! {r#"
version = 1

[[tool]]
backend = "github"
api_url = ""
full_name = "owner/repo"
lane = ""
requested = "1.2.3"
tag_name = "v1.2.3"
"#};

#[test]
fn prints_binary_path_of_shim() {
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
	let fixture = Fixture::new(CONFIG).with_lock(LOCK).with_state(&state);
	let path = fixture.script("github_owner_repo/1.2.3", name, 7);
	let output = fixture.run(OP, &["which", "tool"], &[]);
	let stdout = String::from_utf8(output.stdout).unwrap();
	let stderr = String::from_utf8(output.stderr).unwrap();
	// the script exits with 7 so a zero code means it never ran
	assert_eq!(output.status.code(), Some(0), "{stderr}");
	assert_eq!(stdout, format!("{}\n", path.display()));
}

#[test]
fn reports_unknown_name() {
	let name = if cfg!(windows) { "tool.cmd" } else { "tool" };
	let state = formatdoc! {r#"
	version = 1
	[[shims.other]]
	backend = "github"
	api_url = ""
	full_name = "owner/repo"
	lane = ""
	requested = "1.2.3"
	install_path = "github_owner_repo/1.2.3"
	binary = "{name}"
	"#};
	let fixture = Fixture::new(CONFIG).with_lock(LOCK).with_state(&state);
	fixture.script("github_owner_repo/1.2.3", name, 7);
	let output = fixture.run(OP, &["which", "tool"], &[]);
	let stdout = String::from_utf8(output.stdout).unwrap();
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert_eq!(output.status.code(), Some(1), "{stderr}");
	assert!(stderr.contains("no installed tool provides 'tool'"), "{stderr}");
	// errors go to stderr so stdout stays empty
	assert_eq!(stdout, "");
}
