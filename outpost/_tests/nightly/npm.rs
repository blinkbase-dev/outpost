use std::path::Path;

use indoc::indoc;

use crate::_fixtures::{Fixture, OP};

#[test]
fn installs_and_runs_npm_tool() {
	let config = indoc! {r#"
	[tools]
	"core:node" = "26.15.0"
	"npm:@biomejs/biome" = "2.6.11"
	"#};
	let fixture = Fixture::new(config);
	// npm would otherwise leave its cache in the home directory
	let npm_cache = fixture.dir.path().join("npm_cache");
	let output = fixture.run(OP, &["install"], &[("NPM_CONFIG_CACHE", npm_cache.to_str().unwrap())]);
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(output.status.success(), "{stderr}");
	let stdout = String::from_utf8(output.stdout).unwrap();
	assert!(stdout.contains("npm:@biomejs/biome@2.6.11"), "{stdout}");
	let lock = fixture.lock();
	// the node entry comes first and is covered by the node test
	let npm_lock = lock.split("[[tool]]\n").last().unwrap();
	let expected_npm_lock = indoc! {r#"
	backend = "npm"
	git = ""
	registry = ""
	name = "@biomejs/biome"
	allow_scripts = false
	requested = "2.6.11"
	version = "2.6.11"
	lockfile_version = 3

	[tool.npm_packages]
	"node_modules/@biomejs/biome" = { version = "2.6.11", integrity = "sha512-wq+B0OXvf8+cCQZmkkxA86PGQnzoDnfi5H3fKGMxVSR01eM9ujMHddkTbxGjt1uiUey/H7R6+7NJo7Z6HMY3uA==", bin = { biome = "bin/biome" }, optionalDependencies = { "@biomejs/cli-android-arm64" = "2.6.11", "@biomejs/cli-android-x64" = "2.6.11", "@biomejs/cli-darwin-arm64" = "2.6.11", "@biomejs/cli-darwin-x64" = "2.6.11", "@biomejs/cli-linux-arm64" = "2.6.11", "@biomejs/cli-linux-arm64-musl" = "2.6.11", "@biomejs/cli-linux-x64" = "2.6.11", "@biomejs/cli-linux-x64-musl" = "2.6.11", "@biomejs/cli-win32-arm64" = "2.6.11", "@biomejs/cli-win32-x64" = "2.6.11" } }
	"node_modules/@biomejs/biome/node_modules/@biomejs/cli-android-arm64" = { version = "2.6.11", integrity = "sha512-Mp37LwQa5Hsx3IllHPxMyLniQVJPeFHkQwdBcALlVdZwvuyCNEnHp/fo+Lr1rngQX61FAvnOPUilGdVvYiOWRg==", cpu = ["arm64"], optional = true, os = ["android"] }
	"node_modules/@biomejs/biome/node_modules/@biomejs/cli-android-x64" = { version = "2.6.11", integrity = "sha512-pNHE2s9meCYIwWKnr0fHFk8ulX9VnViLSaU9xNORk/X9v1ix5EUm70OVok835gUpHQzsWpitRaq5+mul4J1Yew==", cpu = ["x64"], optional = true, os = ["android"] }
	"node_modules/@biomejs/biome/node_modules/@biomejs/cli-darwin-arm64" = { version = "2.6.11", integrity = "sha512-KV5LzZDTg3ti8L8nWimjpZpPqBLAnJAH5bRJoBJV7NxIsXWqO1c9/eyI69xNwykuyquo1s/7I/6AY1FjY/BiuQ==", cpu = ["arm64"], optional = true, os = ["darwin"] }
	"node_modules/@biomejs/biome/node_modules/@biomejs/cli-darwin-x64" = { version = "2.6.11", integrity = "sha512-Q0WT/oGzn8DOHqdR+mVwkoiFUSHJRYdArczwmJI8Jlegb3wKXGUBUyhggCsIrAaTEGwCd58K5lKiuWJPicyHEw==", cpu = ["x64"], optional = true, os = ["darwin"] }
	"node_modules/@biomejs/biome/node_modules/@biomejs/cli-linux-arm64" = { version = "2.6.11", integrity = "sha512-0h0khHq1AE5tKHYcDxAE215LAv81pb6ZIvvep6/lzt8oQQIW7VBJ0zdE+JtWUCvEQat+KlOewpdZ+zOgtGMojg==", cpu = ["arm64"], libc = ["glibc"], optional = true, os = ["linux"] }
	"node_modules/@biomejs/biome/node_modules/@biomejs/cli-linux-arm64-musl" = { version = "2.6.11", integrity = "sha512-baKZkRaI7Rpg/5MD4lUtN9hHWA7Zyt76c87Tz8MdYzf4xCmfKMXMD6N0yeMUIbbP90CuRArveB9FhfUFJMV5Ag==", cpu = ["arm64"], libc = ["musl"], optional = true, os = ["linux"] }
	"node_modules/@biomejs/biome/node_modules/@biomejs/cli-linux-x64" = { version = "2.6.11", integrity = "sha512-iibg22h3K7L8/QyoKbw+aVR3t4Is/k/n0Ak2Bu+kxqlVhKvhrk10DZkvyAP6xxN7XJXtJi0fG2KPgG8bmsVwmw==", cpu = ["x64"], libc = ["glibc"], optional = true, os = ["linux"] }
	"node_modules/@biomejs/biome/node_modules/@biomejs/cli-linux-x64-musl" = { version = "2.6.11", integrity = "sha512-bSmJtJWHhdKKpw8sxhPZgHLOeLlcAtC6uXsfUQ+8qLxHwE3zTHYBG766JAvMMkc+MxEa6I5wt9tT2oCWmHUbtA==", cpu = ["x64"], libc = ["musl"], optional = true, os = ["linux"] }
	"node_modules/@biomejs/biome/node_modules/@biomejs/cli-win32-arm64" = { version = "2.6.11", integrity = "sha512-Ihg71B52msrK8ioEQFGtnlRl5h0UFqaJCyJ/sbfzm2WgKVyg9oLQjHvDkKIhy+2okRWhwpWxwi485PbhO5wh0g==", cpu = ["arm64"], optional = true, os = ["win32"] }
	"node_modules/@biomejs/biome/node_modules/@biomejs/cli-win32-x64" = { version = "2.6.11", integrity = "sha512-437Nx3EftvyX0c6HwOPmtehmgjLR5sROsNEilp7sb+6rUmYPTjItsC6AG+Cuhp/xbgi0deMQ9+lyo1CKvxwHJQ==", cpu = ["x64"], optional = true, os = ["win32"] }
	"#};
	assert_eq!(npm_lock, expected_npm_lock);
	let shim = fixture.config_dir.join("shims").join(if cfg!(windows) { "biome.exe" } else { "biome" });
	let op_dir = Path::new(OP).parent().unwrap().to_str().unwrap();
	let output = fixture.run(shim, &["--version"], &[("PATH", op_dir)]);
	let stdout = String::from_utf8(output.stdout).unwrap();
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(output.status.success(), "{stderr}");
	assert!(stdout.contains("2.6.11"), "{stdout}");
}

#[test]
fn installs_and_runs_npm_tool_with_install_script() {
	let config = indoc! {r#"
	[tools]
	"core:node" = "26.15.0"
	"npm:@anthropic-ai/claude-code" = { version = "2.1.346", allow_scripts = true }

	[env]
	NPM_CONFIG_CACHE = "${OUTPOST_CONFIG_DIR}/npm_cache"
	"#};
	let fixture = Fixture::new(config);
	// npm finds the shell that runs install scripts in PATH
	let path = std::env::var("PATH").unwrap();
	let output = fixture.run(OP, &["install"], &[("PATH", path.as_str())]);
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(output.status.success(), "{stderr}");
	assert!(fixture.config_dir.join("npm_cache").exists());
	// claude is a stub that fails until the install script replaces it
	let shim = fixture.config_dir.join("shims").join(if cfg!(windows) { "claude.exe" } else { "claude" });
	let op_dir = Path::new(OP).parent().unwrap().to_str().unwrap();
	let output = fixture.run(shim, &["--version"], &[("PATH", op_dir)]);
	let stdout = String::from_utf8(output.stdout).unwrap();
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(output.status.success(), "{stderr}");
	assert!(stdout.contains("2.1.346"), "{stdout}");
}

#[test]
fn installs_and_runs_npm_tool_from_git() {
	let config = indoc! {r#"
	[tools]
	"core:node" = "26.15.0"
	"npm:semver" = { git = "https://github.com/npm/node-semver#v7.8.6" }

	[env]
	NPM_CONFIG_CACHE = "${OUTPOST_CONFIG_DIR}/npm_cache"
	"#};
	let fixture = Fixture::new(config);
	// npm runs git from PATH to turn the tag into a commit
	let path = std::env::var("PATH").unwrap();
	let output = fixture.run(OP, &["install"], &[("PATH", path.as_str())]);
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(output.status.success(), "{stderr}");
	let stdout = String::from_utf8(output.stdout).unwrap();
	assert!(stdout.contains("npm:semver@7.8.6 (https://github.com/npm/node-semver#v7.8.6)"), "{stdout}");
	let lock = fixture.lock();
	let npm_lock = lock.split("[[tool]]\n").last().unwrap();
	let expected_npm_lock = indoc! {r#"
	backend = "npm"
	git = "https://github.com/npm/node-semver#v7.8.6"
	registry = ""
	name = "semver"
	allow_scripts = false
	requested = "latest"
	version = "7.8.6"
	lockfile_version = 3

	[tool.npm_packages]
	"node_modules/semver" = { version = "7.8.6", resolved = "git+ssh://git@github.com/npm/node-semver.git#b37b033b585ad5e575afeccadb426ea41bc6cea4", bin = { semver = "bin/semver.js" } }
	"#};
	assert_eq!(npm_lock, expected_npm_lock);
	let shim = fixture.config_dir.join("shims").join(if cfg!(windows) { "semver.exe" } else { "semver" });
	let op_dir = Path::new(OP).parent().unwrap().to_str().unwrap();
	let output = fixture.run(shim, &["--help"], &[("PATH", op_dir)]);
	let stdout = String::from_utf8(output.stdout).unwrap();
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(output.status.success(), "{stderr}");
	assert!(stdout.contains("SemVer 7.8.6"), "{stdout}");
}
