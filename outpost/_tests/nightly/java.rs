use std::path::Path;

use indoc::indoc;

use crate::_fixtures::{Fixture, OP};

#[test]
fn installs_and_runs_temurin() {
	let config = indoc! {r#"
	[tools]
	"core:java" = "temurin-21.0.13.1"
	"#};
	let fixture = Fixture::new(config);
	let output = fixture.run(OP, &["install"], &[]);
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(output.status.success(), "{stderr}");
	let stdout = String::from_utf8(output.stdout).unwrap();
	assert!(stdout.contains("core:java@temurin-21.0.13.1+2"), "{stdout}");
	assert!(fixture.config_dir.join("tools").join("core_java").join("temurin_21.0.13.1+2").is_dir());
	let lock = fixture.lock();
	let expected_lock = indoc! {r#"
	version = 1

	[[tool]]
	backend = "java"
	distribution = "temurin"
	requested = "21.0.13.1"
	version = "21.0.13.1+2"

	[[tool.asset]]
	targets = ["x86_64-linux-gnu"]
	url = "https://github.com/adoptium/temurin21-binaries/releases/download/jdk-21.0.13.1%2B2/OpenJDK21U-jdk_x64_linux_hotspot_21.0.13.1_2.tar.gz"
	size = 207869899
	format = "tar_gz"
	integrity = "sha256:bb8a93f9ae6e7a693b2b721e85dbeff26ae1a77447985a8d7afcdd9c7cf6222e"

	[[tool.asset]]
	targets = ["aarch64-linux-gnu"]
	url = "https://github.com/adoptium/temurin21-binaries/releases/download/jdk-21.0.13.1%2B2/OpenJDK21U-jdk_aarch64_linux_hotspot_21.0.13.1_2.tar.gz"
	size = 206031041
	format = "tar_gz"
	integrity = "sha256:8c72816a6b308842d5ed1f13e5826b69c567da4784f7238d7e800efa71fe54b1"

	[[tool.asset]]
	targets = ["x86_64-linux-musl"]
	url = "https://github.com/adoptium/temurin21-binaries/releases/download/jdk-21.0.13.1%2B2/OpenJDK21U-jdk_x64_alpine-linux_hotspot_21.0.13.1_2.tar.gz"
	size = 208065382
	format = "tar_gz"
	integrity = "sha256:87af8e1557222db2a29c9d055c34a317916b4ddbdb91474d04b35229d337193e"

	[[tool.asset]]
	targets = ["aarch64-linux-musl"]
	url = "https://github.com/adoptium/temurin21-binaries/releases/download/jdk-21.0.13.1%2B2/OpenJDK21U-jdk_aarch64_alpine-linux_hotspot_21.0.13.1_2.tar.gz"
	size = 205981559
	format = "tar_gz"
	integrity = "sha256:8e3ef290b2c182fed0f4318dfb928cde1f5b95bf5c28ff4bb236d38b0b177a74"

	[[tool.asset]]
	targets = ["x86_64-macos"]
	url = "https://github.com/adoptium/temurin21-binaries/releases/download/jdk-21.0.13.1%2B2/OpenJDK21U-jdk_x64_mac_hotspot_21.0.13.1_2.tar.gz"
	size = 193986883
	format = "tar_gz"
	integrity = "sha256:1b5eff1741bb83d32e2e19aade71452bb42e40f047c01d3e178d438304c9a26d"

	[[tool.asset]]
	targets = ["aarch64-macos"]
	url = "https://github.com/adoptium/temurin21-binaries/releases/download/jdk-21.0.13.1%2B2/OpenJDK21U-jdk_aarch64_mac_hotspot_21.0.13.1_2.tar.gz"
	size = 199772678
	format = "tar_gz"
	integrity = "sha256:48067f2b7c958ed104a9d8a5749be7d25220b0a356b4d2d1bcfaab3e16ad0b14"

	[[tool.asset]]
	targets = ["x86_64-windows-msvc"]
	url = "https://github.com/adoptium/temurin21-binaries/releases/download/jdk-21.0.13.1%2B2/OpenJDK21U-jdk_x64_windows_hotspot_21.0.13.1_2.zip"
	size = 205447663
	format = "zip"
	integrity = "sha256:bbebea1469996b276683c9299c227b294f85c847039c82633218186a4ad4fbf2"
	"#};
	assert_eq!(lock, expected_lock);
	let shim = fixture.config_dir.join("shims").join(if cfg!(windows) { "java.exe" } else { "java" });
	let op_dir = Path::new(OP).parent().unwrap().to_str().unwrap();
	let output = fixture.run(shim, &["--version"], &[("PATH", op_dir)]);
	let stdout = String::from_utf8(output.stdout).unwrap();
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(output.status.success(), "{stderr}");
	assert!(stdout.contains("openjdk 21.0.13.1"), "{stdout}");
}
