use std::path::Path;

use indoc::indoc;

use crate::_fixtures::{Fixture, OP};

#[test]
fn installs_and_runs_terraform() {
	let config = indoc! {r#"
	[tools]
	"aqua:hashicorp/terraform" = "=1.17.3"
	"#};
	let fixture = Fixture::new(config);
	let output = fixture.run(OP, &["install"], &[]);
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(output.status.success(), "{stderr}");
	let stdout = String::from_utf8(output.stdout).unwrap();
	assert!(stdout.contains("aqua:hashicorp/terraform@v1.17.3"), "{stdout}");
	assert!(fixture.config_dir.join("tools/aqua_hashicorp_terraform/1.17.3").is_dir());
	let lock = fixture.lock();
	// the checksums come from a separate file and the registry has no build for windows arm64
	let expected_lock = indoc! {r#"
	version = 1

	[[tool]]
	backend = "aqua"
	name = "hashicorp/terraform"
	requested = "=1.17.3"
	version = "v1.17.3"

	[[tool.asset]]
	targets = [
	 "x86_64-linux-gnu",
	 "x86_64-linux-musl",
	]
	url = "https://releases.hashicorp.com/terraform/1.17.3/terraform_1.17.3_linux_amd64.zip"
	format = "zip"
	integrity = "sha256:c020da3e2b9e6ab1484119034bfe4233aa2b1669fc10e2455edded020ccd0510"

	[tool.asset.files]
	terraform = "terraform"

	[[tool.asset]]
	targets = [
	 "aarch64-linux-gnu",
	 "aarch64-linux-musl",
	]
	url = "https://releases.hashicorp.com/terraform/1.17.3/terraform_1.17.3_linux_arm64.zip"
	format = "zip"
	integrity = "sha256:f776c79bfd8ab9c2ddef36a2a2c27b8b44f9cd0ab56f7e6ce1e39e5884a985db"

	[tool.asset.files]
	terraform = "terraform"

	[[tool.asset]]
	targets = ["x86_64-macos"]
	url = "https://releases.hashicorp.com/terraform/1.17.3/terraform_1.17.3_darwin_amd64.zip"
	format = "zip"
	integrity = "sha256:f5dc415ff9368b0856f3c97c90191bf4715f9f9cfcbd6e9c9926515cd1f9f2c4"

	[tool.asset.files]
	terraform = "terraform"

	[[tool.asset]]
	targets = ["aarch64-macos"]
	url = "https://releases.hashicorp.com/terraform/1.17.3/terraform_1.17.3_darwin_arm64.zip"
	format = "zip"
	integrity = "sha256:1ec818694f4905a016f34daf131ea6e8a058d1c8fb031eca3b63a19d1f22d184"

	[tool.asset.files]
	terraform = "terraform"

	[[tool.asset]]
	targets = ["x86_64-windows-msvc"]
	url = "https://releases.hashicorp.com/terraform/1.17.3/terraform_1.17.3_windows_amd64.zip"
	format = "zip"
	integrity = "sha256:21755094fca331f6e29c07f8cb43fbf2827416ed35798eea32fcf6dade10b1b9"

	[tool.asset.files]
	terraform = "terraform.exe"
	"#};
	assert_eq!(lock, expected_lock);
	let shim = fixture.config_dir.join("shims").join(if cfg!(windows) { "terraform.exe" } else { "terraform" });
	let op_dir = Path::new(OP).parent().unwrap().to_str().unwrap();
	// terraform would otherwise check for updates and leave a cache in the home directory
	let output = fixture.run(shim, &["--version"], &[("PATH", op_dir), ("CHECKPOINT_DISABLE", "1")]);
	let stdout = String::from_utf8(output.stdout).unwrap();
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(output.status.success(), "{stderr}");
	assert!(stdout.contains("Terraform v1.17.3"), "{stdout}");
}
