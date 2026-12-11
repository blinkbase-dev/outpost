use std::path::Path;

use indoc::indoc;

use crate::_fixtures::{Fixture, OP};

#[test]
fn installs_and_runs_rust() {
	let config = indoc! {r#"
	[tools]
	"core:rust" = { version = "1.100.1", profile = "minimal", components = ["rustfmt"], targets = ["wasm32-unknown-unknown"] }
	"#};
	let fixture = Fixture::new(config);
	// windows falls back to the unwritable C:\Windows when TEMP is unset
	let temp = fixture.dir.path().to_str().unwrap();
	let output = fixture.run(OP, &["install"], &[("TEMP", temp)]);
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(output.status.success(), "{stderr}");
	let stdout = String::from_utf8(output.stdout).unwrap();
	assert!(stdout.contains("core:rust@1.100.1"), "{stdout}");
	let cargo_bin = fixture.config_dir.join("tools").join("core_rust").join("cargo").join("bin");
	let rustup = cargo_bin.join(if cfg!(windows) { "rustup.exe" } else { "rustup" });
	assert!(rustup.is_file());
	let lock = fixture.lock();
	let expected_lock = indoc! {r#"
	version = 1

	[[tool]]
	backend = "rust"
	profile = "minimal"
	components = ["rustfmt"]
	targets = ["wasm32-unknown-unknown"]
	requested = "1.100.1"
	version = "1.100.1"
	"#};
	assert_eq!(lock, expected_lock);
	let shims = fixture.config_dir.join("shims");
	let op_dir = Path::new(OP).parent().unwrap().to_str().unwrap();
	let rustc = shims.join(if cfg!(windows) { "rustc.exe" } else { "rustc" });
	let output = fixture.run(&rustc, &["--version"], &[("PATH", op_dir)]);
	let stdout = String::from_utf8(output.stdout).unwrap();
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(output.status.success(), "{stderr}");
	assert!(stdout.contains("rustc 1.100.1"), "{stdout}");
	let output = fixture.run(&rustc, &["--print", "target-libdir", "--target", "wasm32-unknown-unknown"], &[("PATH", op_dir)]);
	let stdout = String::from_utf8(output.stdout).unwrap();
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(output.status.success(), "{stderr}");
	assert!(Path::new(stdout.trim()).is_dir(), "{stdout}");
	let rustfmt = shims.join(if cfg!(windows) { "rustfmt.exe" } else { "rustfmt" });
	let output = fixture.run(&rustfmt, &["--version"], &[("PATH", op_dir)]);
	let stdout = String::from_utf8(output.stdout).unwrap();
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(output.status.success(), "{stderr}");
	assert!(stdout.contains("rustfmt "), "{stdout}");
}
