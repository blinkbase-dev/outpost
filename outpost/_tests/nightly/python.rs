use std::path::Path;

use indoc::indoc;

use crate::_fixtures::{Fixture, OP};

#[test]
fn installs_and_runs_python() {
	let config = indoc! {r#"
	[tools]
	"core:python" = "3.14.10"
	"#};
	let fixture = Fixture::new(config);
	let output = fixture.run(OP, &["install"], &[]);
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(output.status.success(), "{stderr}");
	let stdout = String::from_utf8(output.stdout).unwrap();
	assert!(stdout.contains("core:python@3.14.10"), "{stdout}");
	assert!(fixture.config_dir.join("tools").join("core_python").join("3.14.10+20261201").is_dir());
	let lock = fixture.lock();
	let expected_lock = indoc! {r#"
	version = 1

	[[tool]]
	backend = "python"
	variant = ""
	x86_64_level = "v1"
	requested = "3.14.10"
	version = "3.14.10"
	build = "20261201"

	[[tool.asset]]
	targets = ["x86_64-linux-gnu"]
	x86_64_level = "v1"
	url = "https://github.com/astral-sh/python-build-standalone/releases/download/20261201/cpython-3.14.10%2B20261201-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz"
	size = 36872459
	format = "tar_gz"
	integrity = "sha256:5fb0ad8fb10728de5e0edc7d70b816263cbeed6760cea9d0bcd9846fd2039589"

	[[tool.asset]]
	targets = ["aarch64-linux-gnu"]
	x86_64_level = "v1"
	url = "https://github.com/astral-sh/python-build-standalone/releases/download/20261201/cpython-3.14.10%2B20261201-aarch64-unknown-linux-gnu-install_only_stripped.tar.gz"
	size = 30820528
	format = "tar_gz"
	integrity = "sha256:c621a9b25eeca6cd6f5d0d7c5b555c3a5d6035703986b0e14625cc181e83a34c"

	[[tool.asset]]
	targets = ["x86_64-linux-musl"]
	x86_64_level = "v1"
	url = "https://github.com/astral-sh/python-build-standalone/releases/download/20261201/cpython-3.14.10%2B20261201-x86_64-unknown-linux-musl-install_only_stripped.tar.gz"
	size = 29172834
	format = "tar_gz"
	integrity = "sha256:9ecf72d5d85a8365e2d981eeb36bc6a9d16c1de371ef7c3fb9d07eee0ee4f6e0"

	[[tool.asset]]
	targets = ["aarch64-linux-musl"]
	x86_64_level = "v1"
	url = "https://github.com/astral-sh/python-build-standalone/releases/download/20261201/cpython-3.14.10%2B20261201-aarch64-unknown-linux-musl-install_only_stripped.tar.gz"
	size = 29383494
	format = "tar_gz"
	integrity = "sha256:72c9726dfecc8f596cfbbd98284e668e03a8474c190e4f912f579c3dce0b35b2"

	[[tool.asset]]
	targets = ["x86_64-macos"]
	x86_64_level = "v1"
	url = "https://github.com/astral-sh/python-build-standalone/releases/download/20261201/cpython-3.14.10%2B20261201-x86_64-apple-darwin-install_only_stripped.tar.gz"
	size = 27072869
	format = "tar_gz"
	integrity = "sha256:644e71fbc22f61118444e0efaa3a20ef1d427c4ebe345916acded7f02f44d8ad"

	[[tool.asset]]
	targets = ["aarch64-macos"]
	x86_64_level = "v1"
	url = "https://github.com/astral-sh/python-build-standalone/releases/download/20261201/cpython-3.14.10%2B20261201-aarch64-apple-darwin-install_only_stripped.tar.gz"
	size = 26931442
	format = "tar_gz"
	integrity = "sha256:3106ec6408d5b9ebbb759ca09a1206e5191223d571af57de5fb34fe8c30fa703"

	[[tool.asset]]
	targets = ["x86_64-windows-msvc"]
	x86_64_level = "v1"
	url = "https://github.com/astral-sh/python-build-standalone/releases/download/20261201/cpython-3.14.10%2B20261201-x86_64-pc-windows-msvc-install_only_stripped.tar.gz"
	size = 23711089
	format = "tar_gz"
	integrity = "sha256:9da2532eff1a9e6615487c342e62dfc023ade01e7c1d55e87ad68b2a034599d3"

	[[tool.asset]]
	targets = ["aarch64-windows-msvc"]
	x86_64_level = "v1"
	url = "https://github.com/astral-sh/python-build-standalone/releases/download/20261201/cpython-3.14.10%2B20261201-aarch64-pc-windows-msvc-install_only_stripped.tar.gz"
	size = 22692734
	format = "tar_gz"
	integrity = "sha256:aa7635583fd271db50458c1ba63b34353b5d728224a7fc5568602bfcd3cfff8b"

	[[tool.asset]]
	targets = ["x86_64-linux-gnu"]
	x86_64_level = "v2"
	url = "https://github.com/astral-sh/python-build-standalone/releases/download/20261201/cpython-3.14.10%2B20261201-x86_64_v2-unknown-linux-gnu-install_only_stripped.tar.gz"
	size = 36866966
	format = "tar_gz"
	integrity = "sha256:4078494bf57ce639687ea4455722094d085c21978e673bebf3746268acdf662b"

	[[tool.asset]]
	targets = ["x86_64-linux-musl"]
	x86_64_level = "v2"
	url = "https://github.com/astral-sh/python-build-standalone/releases/download/20261201/cpython-3.14.10%2B20261201-x86_64_v2-unknown-linux-musl-install_only_stripped.tar.gz"
	size = 29179559
	format = "tar_gz"
	integrity = "sha256:0a94a045ee5e6b0e6b9614ff5731826fb2eb9fd362fcda42e13a048ac3315e1e"

	[[tool.asset]]
	targets = ["x86_64-linux-gnu"]
	x86_64_level = "v3"
	url = "https://github.com/astral-sh/python-build-standalone/releases/download/20261201/cpython-3.14.10%2B20261201-x86_64_v3-unknown-linux-gnu-install_only_stripped.tar.gz"
	size = 37231294
	format = "tar_gz"
	integrity = "sha256:07b6757adf63b4e66cb43b28ba82e456b7ebc3f8992c8b9213afab7bf4cfcdab"

	[[tool.asset]]
	targets = ["x86_64-linux-musl"]
	x86_64_level = "v3"
	url = "https://github.com/astral-sh/python-build-standalone/releases/download/20261201/cpython-3.14.10%2B20261201-x86_64_v3-unknown-linux-musl-install_only_stripped.tar.gz"
	size = 29497975
	format = "tar_gz"
	integrity = "sha256:32e0200f500fa31e6b7419ad7547c6654ae2ecd442672ffd19d9343dc5a36990"

	[[tool.asset]]
	targets = ["x86_64-linux-gnu"]
	x86_64_level = "v4"
	url = "https://github.com/astral-sh/python-build-standalone/releases/download/20261201/cpython-3.14.10%2B20261201-x86_64_v4-unknown-linux-gnu-install_only_stripped.tar.gz"
	size = 37201020
	format = "tar_gz"
	integrity = "sha256:bcf011d555392596c2f776865f48f9d47c54a324f5390e15596a24073f5383ea"

	[[tool.asset]]
	targets = ["x86_64-linux-musl"]
	x86_64_level = "v4"
	url = "https://github.com/astral-sh/python-build-standalone/releases/download/20261201/cpython-3.14.10%2B20261201-x86_64_v4-unknown-linux-musl-install_only_stripped.tar.gz"
	size = 29483503
	format = "tar_gz"
	integrity = "sha256:8d7cc5983c72a23b5969ee8fe046b49141aa9251f79c1f187a880fea868e4605"
	"#};
	assert_eq!(lock, expected_lock);
	let shim = fixture.config_dir.join("shims").join(if cfg!(windows) { "python.exe" } else { "python3" });
	let op_dir = Path::new(OP).parent().unwrap().to_str().unwrap();
	let output = fixture.run(shim, &["--version"], &[("PATH", op_dir)]);
	let stdout = String::from_utf8(output.stdout).unwrap();
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(output.status.success(), "{stderr}");
	assert!(stdout.contains("Python 3.14.10"), "{stdout}");
}
