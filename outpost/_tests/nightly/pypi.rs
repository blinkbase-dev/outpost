use std::path::Path;

use indoc::indoc;

use crate::_fixtures::{Fixture, OP};

#[test]
fn installs_and_runs_pypi_tool() {
	let config = indoc! {r#"
	[tools]
	"core:python" = "3.14.10"
	"github:astral-sh/uv" = "0.13.7"
	"pypi:tqdm" = "4.70.1"
	"#};
	let fixture = Fixture::new(config);
	// uv would otherwise leave its cache in the home directory
	let uv_cache = fixture.dir.path().join("uv_cache");
	let output = fixture.run(OP, &["install"], &[("UV_CACHE_DIR", uv_cache.to_str().unwrap())]);
	let stdout = String::from_utf8(output.stdout).unwrap();
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(output.status.success(), "{stderr}");
	assert!(stdout.contains("pypi:tqdm@4.70.1"), "{stdout}\n{stderr}");
	let lock = fixture.lock();
	let expected_pypi_lock = indoc! {r#"
	backend = "pypi"
	git = ""
	index = ""
	name = "tqdm"
	extras = []
	requested = "4.70.1"
	version = "4.70.1"
	python_version = "3.14"

	[tool.pypi_packages]
	"colorama==0.4.6 ; python_full_version < '3.15' and sys_platform == 'win32'" = ["sha256:08695f5cb7ed6e0531a20572697297273c47b8cae5a63ffc6d6ed5c201be6e44", "sha256:4f1d9991f5acc0ca119f9d443620b77f9d6b33703e51011c16baf57afb285fc6"]
	"tqdm==4.70.1 ; python_full_version < '3.15'" = ["sha256:c293e525e6fef9c20e8728fd4612df02a0aa31bb5fe91ecd93e123b1b7bffa73", "sha256:cefd0eca11b2a37a3aee776544d4f4ae913f02688135b5556b8788dfa474afc4"]
	"#};
	assert!(lock.contains(expected_pypi_lock), "{lock}");
	let shim = fixture.config_dir.join("shims").join(if cfg!(windows) { "tqdm.exe" } else { "tqdm" });
	let op_dir = Path::new(OP).parent().unwrap().to_str().unwrap();
	let output = fixture.run(shim, &["--version"], &[("PATH", op_dir)]);
	let stdout = String::from_utf8(output.stdout).unwrap();
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(output.status.success(), "{stderr}");
	assert!(stdout.contains("4.70.1"), "{stdout}");
}

#[test]
fn installs_and_runs_pypi_tool_from_git() {
	let config = indoc! {r#"
	[tools]
	"core:python" = "3.14.10"
	"github:astral-sh/uv" = "0.13.7"
	"pypi:sampleproject" = { git = "https://github.com/pypa/sampleproject@621e4974ca25ce531773def586ba3ed8e736b3fc" }

	[env]
	UV_CACHE_DIR = "${OUTPOST_CONFIG_DIR}/uv_cache"
	"#};
	let fixture = Fixture::new(config);
	// uv runs git from PATH to fetch the repo
	let path = std::env::var("PATH").unwrap();
	let output = fixture.run(OP, &["install"], &[("PATH", path.as_str())]);
	let stdout = String::from_utf8(output.stdout).unwrap();
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(output.status.success(), "{stderr}");
	assert!(
		stdout.contains("pypi:sampleproject@621e497 (https://github.com/pypa/sampleproject@621e4974ca25ce531773def586ba3ed8e736b3fc)"),
		"{stdout}"
	);
	let lock = fixture.lock();
	let expected_pypi_lock = indoc! {r#"
	backend = "pypi"
	git = "https://github.com/pypa/sampleproject@621e4974ca25ce531773def586ba3ed8e736b3fc"
	index = ""
	name = "sampleproject"
	extras = []
	requested = "latest"
	version = "621e497"
	python_version = "3.14"

	[tool.pypi_packages]
	"peppercorn==0.6 ; python_full_version < '3.15'" = ["sha256:46125cad688a9cf3b08e463bcb797891ee73ece93602a8ea6f14e40d1042d454", "sha256:96d7681d7a04545cfbaf2c6fb66de67b29cfc42421aa263e4c78f2cbb85be4c6"]
	"sampleproject @ git+https://github.com/pypa/sampleproject@621e4974ca25ce531773def586ba3ed8e736b3fc ; python_full_version < '3.15'" = []
	"#};
	assert!(lock.contains(expected_pypi_lock), "{lock}");
	let shim = fixture.config_dir.join("shims").join(if cfg!(windows) { "sample.exe" } else { "sample" });
	let op_dir = Path::new(OP).parent().unwrap().to_str().unwrap();
	let output = fixture.run(shim, &[], &[("PATH", op_dir)]);
	let stdout = String::from_utf8(output.stdout).unwrap();
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(output.status.success(), "{stderr}");
	assert!(stdout.contains("Call your main application code here"), "{stdout}");
}
