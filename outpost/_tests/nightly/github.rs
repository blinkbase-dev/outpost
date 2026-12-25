use std::path::Path;

use indoc::indoc;

use crate::_fixtures::{_install_path, Fixture, OP};

#[test]
fn installs_and_runs_gh() {
	let config = indoc! {r#"
	[tools]
	"github:cli/cli" = "=2.107.0"
	"#};
	let fixture = Fixture::new(config);
	let output = fixture.run(OP, &["install"], &[]);
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(output.status.success(), "{stderr}");
	let stdout = String::from_utf8(output.stdout).unwrap();
	assert!(stdout.contains("github:cli/cli@v2.107.0"), "{stdout}");
	let install_path = _install_path("", "cli_cli", "2.107.0");
	assert!(fixture.config_dir.join("tools").join(install_path).is_dir());
	let lock = fixture.lock();
	let expected_lock = indoc! {r#"
	version = 1

	[[tool]]
	backend = "github"
	api_url = ""
	full_name = "cli/cli"
	lane = ""
	requested = "=2.107.0"
	tag_name = "v2.107.0"

	[[tool.asset]]
	targets = [
	 "x86_64-linux-gnu",
	 "x86_64-linux-musl",
	]
	url = "https://github.com/cli/cli/releases/download/v2.107.0/gh_2.107.0_linux_amd64.tar.gz"
	size = 15217140
	format = "tar_gz"
	integrity = "sha256:3ff57ee1d323cf8ccb836f8fa4e59b9490aec0ebf596478e90f2ddd796bbb270"

	[[tool.asset]]
	targets = [
	 "aarch64-linux-gnu",
	 "aarch64-linux-musl",
	]
	url = "https://github.com/cli/cli/releases/download/v2.107.0/gh_2.107.0_linux_arm64.tar.gz"
	size = 13842874
	format = "tar_gz"
	integrity = "sha256:2aa49071b5cc4665ae6f3af7d513f874fa9a648daf0aa4107f0630444ffbca1f"

	[[tool.asset]]
	targets = ["x86_64-macos"]
	url = "https://github.com/cli/cli/releases/download/v2.107.0/gh_2.107.0_macOS_amd64.zip"
	size = 15907589
	format = "zip"
	integrity = "sha256:fdaeb8bc75e2af94ef5beb57723c9d7521e546070479dffa370f98de95f006be"

	[[tool.asset]]
	targets = ["aarch64-macos"]
	url = "https://github.com/cli/cli/releases/download/v2.107.0/gh_2.107.0_macOS_arm64.zip"
	size = 14294049
	format = "zip"
	integrity = "sha256:91e143fc21df77ec3130b7e68711f71075dd6aae330296f25fc8819a2f574fbe"

	[[tool.asset]]
	targets = ["x86_64-windows-msvc"]
	url = "https://github.com/cli/cli/releases/download/v2.107.0/gh_2.107.0_windows_amd64.zip"
	size = 15381716
	format = "zip"
	integrity = "sha256:c3614688f33174151507c695fecdcf6cb66455106a6c6bcd765d6b1ef71c2135"

	[[tool.asset]]
	targets = ["aarch64-windows-msvc"]
	url = "https://github.com/cli/cli/releases/download/v2.107.0/gh_2.107.0_windows_arm64.zip"
	size = 13805851
	format = "zip"
	integrity = "sha256:1c5eb26bb083ac483871170dfeefb535803b69a327bbebee9b0baa0ca83b3a20"
	"#};
	assert_eq!(lock, expected_lock);
	// the shim runs the extracted binary
	let shim = fixture.config_dir.join("shims").join(if cfg!(windows) { "gh.exe" } else { "gh" });
	let op_dir = Path::new(OP).parent().unwrap().to_str().unwrap();
	let output = fixture.run(shim, &["--version"], &[("PATH", op_dir)]);
	let stdout = String::from_utf8(output.stdout).unwrap();
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(output.status.success(), "{stderr}");
	assert!(stdout.contains("gh version 2.107.0"), "{stdout}");
}

#[test]
fn installs_and_runs_jq() {
	let config = indoc! {r#"
	[tools]
	"github:jqlang/jq" = "jq-1.8.2"
	"#};
	let fixture = Fixture::new(config);
	let output = fixture.run(OP, &["install"], &[]);
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(output.status.success(), "{stderr}");
	let stdout = String::from_utf8(output.stdout).unwrap();
	assert!(stdout.contains("github:jqlang/jq@jq-1.8.2"), "{stdout}");
	let install_path = _install_path("", "jqlang_jq", "jq_1.8.2");
	assert!(fixture.config_dir.join("tools").join(install_path).is_dir());
	let lock = fixture.lock();
	// win64 and windows-amd64 are the same file and the first name is selected
	let expected_lock = indoc! {r#"
	version = 1

	[[tool]]
	backend = "github"
	api_url = ""
	full_name = "jqlang/jq"
	lane = "jq-"
	requested = "1.8.2"
	tag_name = "jq-1.8.2"

	[[tool.asset]]
	targets = [
	 "x86_64-linux-gnu",
	 "x86_64-linux-musl",
	]
	url = "https://github.com/jqlang/jq/releases/download/jq-1.8.2/jq-linux-amd64"
	size = 2267912
	format = "raw"
	integrity = "sha256:b1c22172dd303f3be49e935aa56aa48a8b7a46e0bc838b4997d3bb451495870f"

	[[tool.asset]]
	targets = [
	 "aarch64-linux-gnu",
	 "aarch64-linux-musl",
	]
	url = "https://github.com/jqlang/jq/releases/download/jq-1.8.2/jq-linux-arm64"
	size = 1797688
	format = "raw"
	integrity = "sha256:8b85c817833814ddca00a144c33705546355afccf0cf39b188f3cdb48b852309"

	[[tool.asset]]
	targets = ["x86_64-macos"]
	url = "https://github.com/jqlang/jq/releases/download/jq-1.8.2/jq-macos-amd64"
	size = 871768
	format = "raw"
	integrity = "sha256:e94b266e3c26690550006abe63152b782280f4e14374accdf04cbde844f00bc0"

	[[tool.asset]]
	targets = ["aarch64-macos"]
	url = "https://github.com/jqlang/jq/releases/download/jq-1.8.2/jq-macos-arm64"
	size = 841504
	format = "raw"
	integrity = "sha256:2d75340ba57a4b4b4c8708a21c2dc8e958a48aaa8bba13b27f77f6e4c0eca07e"

	[[tool.asset]]
	targets = ["x86_64-windows-msvc"]
	url = "https://github.com/jqlang/jq/releases/download/jq-1.8.2/jq-win64.exe"
	size = 1035264
	format = "raw"
	integrity = "sha256:a6fc67fedaf9128a3309a1e2ebb8b986aeccf70122ee46d2cb4849e423f0c627"

	[[tool.asset]]
	targets = ["aarch64-windows-msvc"]
	url = "https://github.com/jqlang/jq/releases/download/jq-1.8.2/jq-windows-arm64.exe"
	size = 973312
	format = "raw"
	integrity = "sha256:083b5377392bc57cf27052b6d20a2d927770683bca844632901ff38b4b7b0ac7"
	"#};
	assert_eq!(lock, expected_lock);
	// the shim is named after the repository, not the asset
	let shim = fixture.config_dir.join("shims").join(if cfg!(windows) { "jq.exe" } else { "jq" });
	let op_dir = Path::new(OP).parent().unwrap().to_str().unwrap();
	let output = fixture.run(shim, &["--version"], &[("PATH", op_dir)]);
	let stdout = String::from_utf8(output.stdout).unwrap();
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(output.status.success(), "{stderr}");
	assert!(stdout.contains("jq-1.8.2"), "{stdout}");
}

#[test]
fn installs_and_runs_nextest_lane() {
	let config = indoc! {r#"
	[tools]
	"github:nextest-rs/nextest" = "cargo-nextest-0.9.152"
	"#};
	let fixture = Fixture::new(config);
	let output = fixture.run(OP, &["install"], &[]);
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(output.status.success(), "{stderr}");
	let stdout = String::from_utf8(output.stdout).unwrap();
	assert!(stdout.contains("github:nextest-rs/nextest@cargo-nextest-0.9.152"), "{stdout}");
	let install_path = _install_path("", "nextest_rs_nextest", "cargo_nextest_0.9.152");
	assert!(fixture.config_dir.join("tools").join(install_path).is_dir());
	let lock = fixture.lock();
	// tar.gz ranks above the zip published for the same windows target
	let expected_lock = indoc! {r#"
	version = 1

	[[tool]]
	backend = "github"
	api_url = ""
	full_name = "nextest-rs/nextest"
	lane = "cargo-nextest-"
	requested = "0.9.152"
	tag_name = "cargo-nextest-0.9.152"

	[[tool.asset]]
	targets = ["x86_64-linux-gnu"]
	url = "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-0.9.152/cargo-nextest-0.9.152-x86_64-unknown-linux-gnu.tar.gz"
	size = 12393262
	format = "tar_gz"
	integrity = "sha256:d039b43c3e0958441b6ad0a39c8884d018b3d2e8fb9928f209074b1100b5e17a"

	[[tool.asset]]
	targets = ["aarch64-linux-gnu"]
	url = "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-0.9.152/cargo-nextest-0.9.152-aarch64-unknown-linux-gnu.tar.gz"
	size = 11726610
	format = "tar_gz"
	integrity = "sha256:ca1f81a5b86533eb45ab97e0064aa88e925e53aab9a698ca6331a7cad1f85f07"

	[[tool.asset]]
	targets = ["x86_64-linux-musl"]
	url = "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-0.9.152/cargo-nextest-0.9.152-x86_64-unknown-linux-musl.tar.gz"
	size = 10009996
	format = "tar_gz"
	integrity = "sha256:521c5f790ed07ee69d0a88403d9d86a8c8ab27977f12fc73f22aa4e7e14a0f71"

	[[tool.asset]]
	targets = ["aarch64-linux-musl"]
	url = "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-0.9.152/cargo-nextest-0.9.152-aarch64-unknown-linux-musl.tar.gz"
	size = 9290120
	format = "tar_gz"
	integrity = "sha256:f168dbfe9c9c3a4b247cf10d9c260f3dac90a1373f5c4b1bfd3b0b8ac8d77095"

	[[tool.asset]]
	targets = [
	 "x86_64-macos",
	 "aarch64-macos",
	]
	url = "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-0.9.152/cargo-nextest-0.9.152-universal-apple-darwin.tar.gz"
	size = 17256724
	format = "tar_gz"
	integrity = "sha256:2fadf57df4243e691f088ee3bff4f4ab9af16da0c95a1db84b5cb1685e098a76"

	[[tool.asset]]
	targets = ["x86_64-windows-msvc"]
	url = "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-0.9.152/cargo-nextest-0.9.152-x86_64-pc-windows-msvc.tar.gz"
	size = 8210915
	format = "tar_gz"
	integrity = "sha256:0384fc89a5a547d4fd5e183fcc101d31dba2837feafd8e64d5ea003a0ddb1941"

	[[tool.asset]]
	targets = ["aarch64-windows-msvc"]
	url = "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-0.9.152/cargo-nextest-0.9.152-aarch64-pc-windows-msvc.tar.gz"
	size = 7709268
	format = "tar_gz"
	integrity = "sha256:dfdfc60a235866dbd5330102194e8f9f4fe06a2c34f6810b79c3c7e768c718e3"
	"#};
	assert_eq!(lock, expected_lock);
	let shim = fixture
		.config_dir
		.join("shims")
		.join(if cfg!(windows) { "cargo-nextest.exe" } else { "cargo-nextest" });
	let op_dir = Path::new(OP).parent().unwrap().to_str().unwrap();
	let output = fixture.run(shim, &["nextest", "--version"], &[("PATH", op_dir)]);
	let stdout = String::from_utf8(output.stdout).unwrap();
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(output.status.success(), "{stderr}");
	assert!(stdout.contains("cargo-nextest 0.9.152"), "{stdout}");
}

#[test]
fn installs_and_runs_qpdf() {
	let config = indoc! {r#"
	[tools]
	"github:qpdf/qpdf" = "12.4.3"
	"#};
	let fixture = Fixture::new(config);
	let output = fixture.run(OP, &["install"], &[]);
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(output.status.success(), "{stderr}");
	let stdout = String::from_utf8(output.stdout).unwrap();
	assert!(stdout.contains("github:qpdf/qpdf@v12.4.3"), "{stdout}");
	let install_path = _install_path("", "qpdf_qpdf", "12.4.3");
	assert!(fixture.config_dir.join("tools").join(install_path).is_dir());
	let lock = fixture.lock();
	let expected_lock = indoc! {r#"
	version = 1

	[[tool]]
	backend = "github"
	api_url = ""
	full_name = "qpdf/qpdf"
	lane = ""
	requested = "12.4.3"
	tag_name = "v12.4.3"

	[[tool.asset]]
	targets = [
	 "x86_64-linux-gnu",
	 "x86_64-linux-musl",
	]
	url = "https://github.com/qpdf/qpdf/releases/download/v12.4.3/qpdf-12.4.3-bin-linux-x86_64.zip"
	size = 4045728
	format = "zip"
	integrity = "sha256:03de273657212297dd27d1c7d827e30b181a96dac7f0ce8466f20b38455c1781"

	[[tool.asset]]
	targets = [
	 "aarch64-linux-gnu",
	 "aarch64-linux-musl",
	]
	url = "https://github.com/qpdf/qpdf/releases/download/v12.4.3/qpdf-12.4.3-bin-linux-aarch64.zip"
	size = 3875582
	format = "zip"
	integrity = "sha256:6141a6ab3e94f48de878748981c3a14601f56d504fca972fea642dc17595d67d"

	[[tool.asset]]
	targets = ["x86_64-macos"]
	url = "https://github.com/qpdf/qpdf/releases/download/v12.4.3/qpdf-12.4.3-bin-macos-x86_64.zip"
	size = 2978864
	format = "zip"
	integrity = "sha256:0cb25c87144b084f4b964c032490c89d4af174cd6fde58204194250726f29778"

	[[tool.asset]]
	targets = ["aarch64-macos"]
	url = "https://github.com/qpdf/qpdf/releases/download/v12.4.3/qpdf-12.4.3-bin-macos-arm64.zip"
	size = 3230004
	format = "zip"
	integrity = "sha256:037bd95c5ebce1fea87ee4da7e4c03a0fa1dd3aba048965e0fd666280154f7bb"

	[[tool.asset]]
	targets = ["x86_64-windows-msvc"]
	url = "https://github.com/qpdf/qpdf/releases/download/v12.4.3/qpdf-12.4.3-msvc64.zip"
	size = 28114690
	format = "zip"
	integrity = "sha256:ca71e0cf021ba87613d791ac4c5ce735c10b6e21aee3ed1dae40a87f48cb7e30"

	[[tool.asset]]
	targets = ["aarch64-windows-msvc"]
	url = "https://github.com/qpdf/qpdf/releases/download/v12.4.3/qpdf-12.4.3-msvc-arm64.zip"
	size = 29308453
	format = "zip"
	integrity = "sha256:b3dbb3a1e478b3cecdb9d0b35fefc5477e06eb3aeeede91443998c6885dc39b6"
	"#};
	assert_eq!(lock, expected_lock);
	let shim = fixture.config_dir.join("shims").join(if cfg!(windows) { "qpdf.exe" } else { "qpdf" });
	let op_dir = Path::new(OP).parent().unwrap().to_str().unwrap();
	let output = fixture.run(shim, &["--version"], &[("PATH", op_dir)]);
	let stdout = String::from_utf8(output.stdout).unwrap();
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(output.status.success(), "{stderr}");
	assert!(stdout.contains("qpdf version 12.4.3"), "{stdout}");
}
