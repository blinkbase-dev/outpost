use std::path::Path;

use indoc::indoc;

use crate::_fixtures::{Fixture, OP};

#[test]
fn installs_and_runs_node() {
	let config = indoc! {r#"
	[tools]
	"core:node" = "26.15.0"
	"#};
	let fixture = Fixture::new(config);
	let output = fixture.run(OP, &["install"], &[]);
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(output.status.success(), "{stderr}");
	let stdout = String::from_utf8(output.stdout).unwrap();
	assert!(stdout.contains("core:node@v26.15.0"), "{stdout}");
	assert!(fixture.config_dir.join("tools").join("core_node").join("26.15.0").is_dir());
	let lock = fixture.lock();
	let expected_lock = indoc! {r#"
	version = 1

	[[tool]]
	backend = "node"
	requested = "26.15.0"
	version = "v26.15.0"

	[[tool.asset]]
	targets = ["x86_64-linux-gnu"]
	url = "https://nodejs.org/dist/v26.15.0/node-v26.15.0-linux-x64.tar.gz"
	size = 63894106
	format = "tar_gz"
	integrity = "sha256:a531f5c08156828506cb0db029ef0ed4c4411482a2961763bcb1408ff2dbc0c0"

	[[tool.asset]]
	targets = ["aarch64-linux-gnu"]
	url = "https://nodejs.org/dist/v26.15.0/node-v26.15.0-linux-arm64.tar.gz"
	size = 63135532
	format = "tar_gz"
	integrity = "sha256:7fee839b2ac4e5f1ed4cf56c2e484b317e9ca8e06b7829fa10ba465a98251e67"

	[[tool.asset]]
	targets = ["x86_64-linux-musl"]
	url = "https://nodejs.org/dist/v26.15.0/node-v26.15.0-linux-x64-musl.tar.gz"
	size = 62603218
	format = "tar_gz"
	integrity = "sha256:1185c0f0c81e4ae00f307b783b22d64b15e9f6b048666e35f4d7c199808ef820"

	[[tool.asset]]
	targets = ["x86_64-macos"]
	url = "https://nodejs.org/dist/v26.15.0/node-v26.15.0-darwin-x64.tar.gz"
	size = 59860348
	format = "tar_gz"
	integrity = "sha256:4cb7bb2d4757f21159359588d340a77df31c6055af4948e0891de910474f7f06"

	[[tool.asset]]
	targets = ["aarch64-macos"]
	url = "https://nodejs.org/dist/v26.15.0/node-v26.15.0-darwin-arm64.tar.gz"
	size = 58355930
	format = "tar_gz"
	integrity = "sha256:6de622de10ad1bd66a25d6d5d9cef09aafc9b9985a79e83dfa0d52f0c93be406"

	[[tool.asset]]
	targets = ["x86_64-windows-msvc"]
	url = "https://nodejs.org/dist/v26.15.0/node-v26.15.0-win-x64.zip"
	size = 41178511
	format = "zip"
	integrity = "sha256:879421a4c4fc4c77a55c8e12ac1e1dadb3c4d4a52292d89d86a853468ba97f53"

	[[tool.asset]]
	targets = ["aarch64-windows-msvc"]
	url = "https://nodejs.org/dist/v26.15.0/node-v26.15.0-win-arm64.zip"
	size = 36840146
	format = "zip"
	integrity = "sha256:bc314197252db356d936f0e3d9c5e6f7fe3440769d1e34360994dae99cbdf32b"
	"#};
	assert_eq!(lock, expected_lock);
	let shim = fixture.config_dir.join("shims").join(if cfg!(windows) { "node.exe" } else { "node" });
	let op_dir = Path::new(OP).parent().unwrap().to_str().unwrap();
	let output = fixture.run(shim, &["--version"], &[("PATH", op_dir)]);
	let stdout = String::from_utf8(output.stdout).unwrap();
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(output.status.success(), "{stderr}");
	assert!(stdout.contains("v26.15.0"), "{stdout}");
}
