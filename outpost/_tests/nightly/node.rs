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
	url = "https://nodejs.org/dist/v26.15.0/node-v26.15.0-linux-x64.tar.xz"
	size = 34798980
	format = "tar_xz"
	integrity = "sha256:8cca2e7a67e8e7d21ba7929638b18c5ad1c77a3229c1105b687dd1522b7c3fc6"

	[[tool.asset]]
	targets = ["aarch64-linux-gnu"]
	url = "https://nodejs.org/dist/v26.15.0/node-v26.15.0-linux-arm64.tar.xz"
	size = 33372680
	format = "tar_xz"
	integrity = "sha256:9e5b85bcf94d014fa1790a3215f9d72974ad5832fa9f9b9459fa01d415fd30af"

	[[tool.asset]]
	targets = ["x86_64-linux-musl"]
	url = "https://nodejs.org/dist/v26.15.0/node-v26.15.0-linux-x64-musl.tar.xz"
	size = 33872524
	format = "tar_xz"
	integrity = "sha256:849aafad2cb8c9d5c606206d1bb391c09f5f28e6fc09765ec93e6310e3b9229b"

	[[tool.asset]]
	targets = ["x86_64-macos"]
	url = "https://nodejs.org/dist/v26.15.0/node-v26.15.0-darwin-x64.tar.xz"
	size = 32735412
	format = "tar_xz"
	integrity = "sha256:6ea62e191315c53c3151e0e28ea4bf7c170b72872774d34f9d7176b5f411aa22"

	[[tool.asset]]
	targets = ["aarch64-macos"]
	url = "https://nodejs.org/dist/v26.15.0/node-v26.15.0-darwin-arm64.tar.xz"
	size = 30716096
	format = "tar_xz"
	integrity = "sha256:301ba5407ac685098145d542eebcba79937595064d4b65a57a94321821c2cf1f"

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
