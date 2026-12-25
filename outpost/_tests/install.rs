use std::path::{Path, PathBuf};

use flate2::Compression;
use flate2::write::GzEncoder;
use indoc::{formatdoc, indoc};
use serde_json::json;
use sha2::{Digest, Sha256};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::_fixtures::{_install_path, _toml_path, DEV, Fixture, OP};

fn _tarball(files: &[(&Path, &[u8])]) -> Vec<u8> {
	let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
	for (name, bytes) in files {
		let mut header = tar::Header::new_gnu();
		header.set_path(name).unwrap();
		header.set_size(bytes.len() as u64);
		header.set_mode(0o755);
		header.set_cksum();
		builder.append(&header, *bytes).unwrap();
	}
	builder.into_inner().unwrap().finish().unwrap()
}

fn _release_data(server: &MockServer, version: &str) -> (serde_json::Value, Vec<u8>, String, &'static str) {
	// pick an asset name that the selector accepts on this host
	let libc = if cfg!(windows) { "msvc" } else { "gnu" };
	let asset = format!("tool-{}-{}-{libc}.tar.gz", std::env::consts::OS, std::env::consts::ARCH);
	let binary = if cfg!(windows) { "tool.exe" } else { "tool" };
	let helper = if cfg!(windows) { "helper.exe" } else { "helper" };
	let nested = Path::new("bin").join(helper);
	let content = format!("binary {version}");
	let bytes = _tarball(&[(Path::new(binary), content.as_bytes()), (&nested, content.as_bytes())]);
	let release = json!({
		"tag_name": format!("v{version}"),
		"draft": false,
		"prerelease": false,
		"assets": [{
			"name": asset,
			"browser_download_url": format!("{}/owner/repo/releases/download/v{version}/{asset}", server.uri()),
			"size": bytes.len(),
			"digest": format!("sha256:{}", _sha256(&bytes)),
		}],
	});
	(release, bytes, asset, binary)
}

async fn _mock_release(server: &MockServer, version: &str) -> (String, &'static str) {
	let (release, bytes, asset, binary) = _release_data(server, version);
	Mock::given(method("GET"))
		.and(path(format!("/repos/owner/repo/releases/tags/{version}")))
		.respond_with(ResponseTemplate::new(200).set_body_json(release.clone()))
		.mount(server)
		.await;
	Mock::given(method("GET"))
		.and(path("/repos/owner/repo/releases/latest"))
		.respond_with(ResponseTemplate::new(200).set_body_json(release.clone()))
		.mount(server)
		.await;
	Mock::given(method("GET"))
		.and(path("/repos/owner/repo/releases"))
		.respond_with(ResponseTemplate::new(200).set_body_json(json!([release])))
		.mount(server)
		.await;
	Mock::given(method("GET"))
		.and(path(format!("/owner/repo/releases/download/v{version}/{asset}")))
		.respond_with(ResponseTemplate::new(200).set_body_bytes(bytes))
		.mount(server)
		.await;
	(asset, binary)
}

// names this host the way the lock does
fn _lock_target() -> String {
	let libc = if cfg!(target_env = "gnu") {
		"-gnu"
	} else if cfg!(target_env = "musl") {
		"-musl"
	} else if cfg!(target_env = "msvc") {
		"-msvc"
	} else {
		""
	};
	format!("{}-{}{libc}", std::env::consts::ARCH, std::env::consts::OS)
}

fn _sha256(bytes: &[u8]) -> String {
	Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

#[test]
fn skips_installed_tools() {
	let runtime = tokio::runtime::Runtime::new().unwrap();
	let server = runtime.block_on(MockServer::start());
	let api_url = server.uri();
	let (asset, _) = runtime.block_on(_mock_release(&server, "1.0.0"));
	let config = formatdoc! {r#"
	[tools]
	"github:owner/repo" = {{ version = "=1.0.0", api_url = "{api_url}" }}
	"#};
	let fixture = Fixture::new(&config);
	let first = fixture.run(OP, &["install"], &[DEV]);
	assert!(first.status.success(), "{}", String::from_utf8_lossy(&first.stderr));
	let second = fixture.run(OP, &["install"], &[DEV]);
	assert!(second.status.success(), "{}", String::from_utf8_lossy(&second.stderr));
	// the lock entry and installed dir make the second run a no-op
	assert!(second.stdout.is_empty(), "{}", String::from_utf8_lossy(&second.stdout));
	let requests = runtime.block_on(server.received_requests()).unwrap();
	let paths: Vec<String> = requests.iter().map(|request| request.url.path().to_owned()).collect();
	assert_eq!(paths, vec![
		"/repos/owner/repo/releases/tags/1.0.0".to_owned(),
		format!("/owner/repo/releases/download/v1.0.0/{asset}"),
	]);
}

mod github {
	use super::*;

	#[test]
	fn installs_github_release() {
		let runtime = tokio::runtime::Runtime::new().unwrap();
		let server = runtime.block_on(MockServer::start());
		let api_url = server.uri();
		let (asset, binary) = runtime.block_on(_mock_release(&server, "1.0.0"));
		// install against the mock server
		let config = formatdoc! {r#"
		[tools]
		"github:owner/repo" = {{ version = "=1.0.0", api_url = "{api_url}" }}
		"#};
		let fixture = Fixture::new(&config);
		let output = fixture.run(OP, &["install"], &[DEV]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		let stdout = String::from_utf8(output.stdout).unwrap();
		assert!(stdout.contains("github:owner/repo@v1.0.0"), "{stdout}");
		// the binary is extracted into the origin/repo/tag directory
		let install_path = _install_path(&api_url, "owner_repo", "1.0.0");
		let installed = fixture.config_dir.join("tools").join(&install_path).join(binary);
		assert_eq!(std::fs::read(&installed).unwrap(), b"binary 1.0.0".as_slice());
		// the lock records the origin, the resolved tag and the downloaded asset with its digest
		let (_, bytes, _, _) = _release_data(&server, "1.0.0");
		let (target, size, sha256) = (_lock_target(), bytes.len(), _sha256(&bytes));
		let lock = fixture.lock();
		let expected_lock = formatdoc! {r#"
		version = 1

		[[tool]]
		backend = "github"
		api_url = "{api_url}/"
		full_name = "owner/repo"
		lane = ""
		requested = "=1.0.0"
		tag_name = "v1.0.0"

		[[tool.asset]]
		targets = ["{target}"]
		url = "{api_url}/owner/repo/releases/download/v1.0.0/{asset}"
		size = {size}
		format = "tar_gz"
		integrity = "sha256:{sha256}"
		"#};
		assert_eq!(lock, expected_lock);
		// the binary is indexed and a shim is generated for it
		let state = fixture.state();
		let install_path_toml = _toml_path(&install_path);
		let helper_toml = _toml_path(&Path::new("bin").join(if cfg!(windows) { "helper.exe" } else { "helper" }));
		let expected_state = formatdoc! {r#"
		version = 1
		registered_paths = []

		[binaries.{install_path_toml}]
		search_paths = [""]
		binaries = [
		 "{binary}",
		 {helper_toml},
		]

		[[shims.helper]]
		backend = "github"
		api_url = "{api_url}/"
		full_name = "owner/repo"
		lane = ""
		requested = "=1.0.0"
		install_path = {install_path_toml}
		binary = {helper_toml}

		[[shims.tool]]
		backend = "github"
		api_url = "{api_url}/"
		full_name = "owner/repo"
		lane = ""
		requested = "=1.0.0"
		install_path = {install_path_toml}
		binary = "{binary}"
		"#};
		assert_eq!(state, expected_state);
		let shim = fixture.config_dir.join("shims").join(binary);
		assert!(shim.exists());
		// the first tag candidate resolves, so the fallback is never requested
		let requests = runtime.block_on(server.received_requests()).unwrap();
		let paths: Vec<String> = requests.iter().map(|request| request.url.path().to_owned()).collect();
		assert_eq!(paths, vec![
			"/repos/owner/repo/releases/tags/1.0.0".to_owned(),
			format!("/owner/repo/releases/download/v1.0.0/{asset}"),
		]);
	}

	#[test]
	fn installs_raw_binary_named_after_repo() {
		let runtime = tokio::runtime::Runtime::new().unwrap();
		let server = runtime.block_on(MockServer::start());
		let api_url = server.uri();
		let libc = if cfg!(windows) { "msvc" } else { "gnu" };
		let asset = format!("tool-{}-{}-{libc}{}", std::env::consts::OS, std::env::consts::ARCH, std::env::consts::EXE_SUFFIX);
		let release = json!({
			"tag_name": "v1.0.0",
			"draft": false,
			"prerelease": false,
			"assets": [{
				"name": asset,
				"browser_download_url": format!("{api_url}/owner/repo/releases/download/v1.0.0/{asset}"),
				"size": 6,
				"digest": format!("sha256:{}", _sha256(b"binary")),
			}],
		});
		let mock = Mock::given(method("GET"))
			.and(path("/repos/owner/repo/releases/tags/1.0.0"))
			.respond_with(ResponseTemplate::new(200).set_body_json(release));
		runtime.block_on(mock.mount(&server));
		let mock = Mock::given(method("GET"))
			.and(path(format!("/owner/repo/releases/download/v1.0.0/{asset}")))
			.respond_with(ResponseTemplate::new(200).set_body_bytes(b"binary"));
		runtime.block_on(mock.mount(&server));
		let config = formatdoc! {r#"
		[tools]
		"github:owner/repo" = {{ version = "=1.0.0", api_url = "{api_url}" }}
		"#};
		let fixture = Fixture::new(&config);
		let output = fixture.run(OP, &["install"], &[DEV]);
		assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
		// the command is named after the repository, not the asset
		let binary = format!("repo{}", std::env::consts::EXE_SUFFIX);
		let install_path = _install_path(&api_url, "owner_repo", "1.0.0");
		let installed = fixture.config_dir.join("tools").join(install_path).join(&binary);
		assert_eq!(std::fs::read(installed).unwrap(), b"binary");
		assert!(fixture.config_dir.join("shims").join(&binary).exists());
	}

	#[test]
	fn installs_two_versions_of_same_tool() {
		let runtime = tokio::runtime::Runtime::new().unwrap();
		let server = runtime.block_on(MockServer::start());
		let api_url = server.uri();
		let (asset, binary) = runtime.block_on(_mock_release(&server, "1.0.0"));
		runtime.block_on(_mock_release(&server, "2.0.0"));
		let one = formatdoc! {r#"
		[tools]
		"github:owner/repo" = {{ version = "=1.0.0", api_url = "{api_url}" }}
		"#};
		let two = formatdoc! {r#"
		[tools]
		"github:owner/repo" = {{ version = "=2.0.0", api_url = "{api_url}" }}
		"#};
		let fixture = Fixture::new(&one).with_env("dev", &two);
		let output = fixture.run(OP, &["install"], &[DEV]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		let stdout = String::from_utf8(output.stdout).unwrap();
		assert!(stdout.contains("github:owner/repo@v1.0.0"), "{stdout}");
		assert!(stdout.contains("github:owner/repo@v2.0.0"), "{stdout}");
		// each version is extracted into its own directory
		let one_path = _install_path(&api_url, "owner_repo", "1.0.0");
		let two_path = _install_path(&api_url, "owner_repo", "2.0.0");
		let tools = fixture.config_dir.join("tools");
		assert_eq!(std::fs::read(tools.join(&one_path).join(binary)).unwrap(), b"binary 1.0.0".as_slice());
		assert_eq!(std::fs::read(tools.join(&two_path).join(binary)).unwrap(), b"binary 2.0.0".as_slice());
		// each config locks its own version in its own lock
		let (_, one_bytes, _, _) = _release_data(&server, "1.0.0");
		let (_, two_bytes, _, _) = _release_data(&server, "2.0.0");
		let target = _lock_target();
		let (one_size, one_sha256) = (one_bytes.len(), _sha256(&one_bytes));
		let (two_size, two_sha256) = (two_bytes.len(), _sha256(&two_bytes));
		let one_lock = fixture.lock();
		let expected_one_lock = formatdoc! {r#"
		version = 1

		[[tool]]
		backend = "github"
		api_url = "{api_url}/"
		full_name = "owner/repo"
		lane = ""
		requested = "=1.0.0"
		tag_name = "v1.0.0"

		[[tool.asset]]
		targets = ["{target}"]
		url = "{api_url}/owner/repo/releases/download/v1.0.0/{asset}"
		size = {one_size}
		format = "tar_gz"
		integrity = "sha256:{one_sha256}"
		"#};
		assert_eq!(one_lock, expected_one_lock);
		let two_lock = fixture.env_lock("dev");
		let expected_two_lock = formatdoc! {r#"
		version = 1

		[[tool]]
		backend = "github"
		api_url = "{api_url}/"
		full_name = "owner/repo"
		lane = ""
		requested = "=2.0.0"
		tag_name = "v2.0.0"

		[[tool.asset]]
		targets = ["{target}"]
		url = "{api_url}/owner/repo/releases/download/v2.0.0/{asset}"
		size = {two_size}
		format = "tar_gz"
		integrity = "sha256:{two_sha256}"
		"#};
		assert_eq!(two_lock, expected_two_lock);
		// both releases are resolved and downloaded
		let mut paths: Vec<String> = runtime
			.block_on(server.received_requests())
			.unwrap()
			.iter()
			.map(|request| request.url.path().to_owned())
			.collect();
		paths.sort();
		assert_eq!(paths, vec![
			format!("/owner/repo/releases/download/v1.0.0/{asset}"),
			format!("/owner/repo/releases/download/v2.0.0/{asset}"),
			"/repos/owner/repo/releases/tags/1.0.0".to_owned(),
			"/repos/owner/repo/releases/tags/2.0.0".to_owned(),
		]);
	}

	#[test]
	fn reports_failed_install_per_origin() {
		let runtime = tokio::runtime::Runtime::new().unwrap();
		let server = runtime.block_on(MockServer::start());
		let api_url = server.uri();
		let config = formatdoc! {r#"
		[tools]
		"github:owner/repo" = {{ version = "=1.0.0", api_url = "{api_url}" }}
		"#};
		let fixture = Fixture::new(&config).with_env("dev", &config);
		let output = fixture.run(OP, &["install"], &[DEV]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(!output.status.success(), "{stderr}");
		assert!(stderr.contains(&format!("github:owner/repo@=1.0.0 ({api_url}/): no release found")), "{stderr}");
		// a failed resolve names every config that requested the tool
		let system = std::fs::canonicalize(fixture.config_dir.join("outpost.toml")).unwrap().display().to_string();
		let dev = std::fs::canonicalize(fixture.config_dir.join("outpost.dev.toml"))
			.unwrap()
			.display()
			.to_string();
		assert!(stderr.contains(&format!("  from {system}")), "{stderr}");
		assert!(stderr.contains(&format!("  from {dev}")), "{stderr}");
		// both tag candidates are tried, and nothing is installed
		let mut paths: Vec<String> = runtime
			.block_on(server.received_requests())
			.unwrap()
			.iter()
			.map(|request| request.url.path().to_owned())
			.collect();
		paths.sort();
		assert_eq!(paths, vec![
			"/repos/owner/repo/releases/tags/1.0.0".to_owned(),
			"/repos/owner/repo/releases/tags/v1.0.0".to_owned(),
		]);
		// no lock changed so none is written
		assert!(!fixture.config_dir.join("outpost.lock").exists());
		assert!(!fixture.config_dir.join("outpost.dev.lock").exists());
		assert_eq!(std::fs::read_dir(fixture.config_dir.join("tools")).unwrap().count(), 0);
	}
}

mod java {
	use super::*;

	#[test]
	fn installs_temurin_release() {
		let runtime = tokio::runtime::Runtime::new().unwrap();
		let server = runtime.block_on(MockServer::start());
		let api_url = server.uri();
		// the mac archive keeps the jdk in contents/home and info.plist keeps contents intact
		let jdk = Path::new("jdk-21.0.13.1+2");
		let (wrapper, java, javac, extra) = if cfg!(windows) {
			(
				jdk.to_owned(),
				Path::new("bin").join("java.exe"),
				Path::new("bin").join("javac.exe"),
				Path::new("lib").join("server").join("jvm.dll"),
			)
		} else if cfg!(target_os = "macos") {
			(
				jdk.join("Contents"),
				Path::new("Home").join("bin").join("java"),
				Path::new("Home").join("bin").join("javac"),
				PathBuf::from("Info.plist"),
			)
		} else {
			(
				jdk.to_owned(),
				Path::new("bin").join("java"),
				Path::new("bin").join("javac"),
				Path::new("lib").join("server").join("libjvm.so"),
			)
		};
		let (java_toml, javac_toml) = (_toml_path(&java), _toml_path(&javac));
		let bytes = _tarball(&[
			(&wrapper.join(&java), b"java 21.0.13.1+2".as_slice()),
			(&wrapper.join(&javac), b"javac 21.0.13.1+2".as_slice()),
			(&wrapper.join(&extra), b"".as_slice()),
		]);
		let checksum = _sha256(&bytes);
		// the binary names this host the way temurin does
		let os = match std::env::consts::OS {
			"linux" if cfg!(target_env = "musl") => "alpine-linux",
			"macos" => "mac",
			os => os,
		};
		let arch = match std::env::consts::ARCH {
			"x86_64" => "x64",
			arch => arch,
		};
		let name = format!("OpenJDK21U-jdk_{arch}_{os}_hotspot_21.0.13.1_2.tar.gz");
		let archive_path = format!("/temurin21-binaries/releases/download/jdk-21.0.13.1+2/{name}");
		let releases = json!([{
			"release_name": "jdk-21.0.13.1+2",
			"binaries": [{
				"os": os,
				"architecture": arch,
				"package": {
					"name": name,
					"link": format!("{}{archive_path}", server.uri()),
					"checksum": checksum,
					"size": bytes.len(),
				},
			}],
			"version_data": { "major": 21, "minor": 0, "security": 13, "patch": 1 },
		}]);
		runtime.block_on(async {
			Mock::given(method("GET"))
				.and(path("/v3/assets/feature_releases/21/ga"))
				.respond_with(ResponseTemplate::new(200).set_body_json(releases))
				.mount(&server)
				.await;
			Mock::given(method("GET"))
				.and(path(&archive_path))
				.respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.clone()))
				.mount(&server)
				.await;
		});
		let config = formatdoc! {r#"
		[tools]
		"core:java" = "temurin-21"
		"#};
		let fixture = Fixture::new(&config);
		let env = [
			DEV,
			("OUTPOST_TEMURIN_API_URL", api_url.as_str()),
			("OUTPOST_TEMURIN_DOWNLOAD_URL", api_url.as_str()),
		];
		let output = fixture.run(OP, &["install"], &env);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		let stdout = String::from_utf8(output.stdout).unwrap();
		assert!(stdout.contains("core:java@temurin-21.0.13.1+2"), "{stdout}");
		// the jdk directory is stripped so the binaries sit under the install path
		let install_dir = fixture.config_dir.join("tools").join("core_java").join("temurin_21.0.13.1+2");
		assert_eq!(std::fs::read(install_dir.join(&java)).unwrap(), b"java 21.0.13.1+2".as_slice());
		// both binaries are indexed under the default search path and get shims
		let state = fixture.state();
		let install_path_toml = _toml_path(&PathBuf::from("core_java").join("temurin_21.0.13.1+2"));
		let search_path = if cfg!(target_os = "macos") { "Home" } else { "" };
		let expected_state = formatdoc! {r#"
		version = 1
		registered_paths = []

		[binaries.{install_path_toml}]
		search_paths = ["{search_path}"]
		binaries = [
		 {java_toml},
		 {javac_toml},
		]

		[[shims.java]]
		backend = "java"
		distribution = "temurin"
		requested = "21"
		install_path = {install_path_toml}
		binary = {java_toml}

		[[shims.javac]]
		backend = "java"
		distribution = "temurin"
		requested = "21"
		install_path = {install_path_toml}
		binary = {javac_toml}
		"#};
		assert_eq!(state, expected_state);
		let shims = fixture.config_dir.join("shims");
		let (java_shim, javac_shim) = if cfg!(windows) { ("java.exe", "javac.exe") } else { ("java", "javac") };
		assert!(shims.join(java_shim).exists());
		assert!(shims.join(javac_shim).exists());
		// the size comes from the api so the archive is fetched without a head request
		let requests = runtime.block_on(server.received_requests()).unwrap();
		let calls: Vec<String> = requests.iter().map(|request| format!("{} {}", request.method, request.url.path())).collect();
		let expected_calls = ["GET /v3/assets/feature_releases/21/ga".to_owned(), format!("GET {archive_path}")];
		assert_eq!(calls, expected_calls);
	}
}

mod node {
	use super::*;

	pub(super) async fn _mock_node_release(server: &MockServer) -> (String, PathBuf) {
		// pick an archive name that the selector accepts on this host
		let wrapper = format!("node-v26.13.1-{}-{}", std::env::consts::OS, std::env::consts::ARCH);
		let name = format!("{wrapper}.tar.gz");
		// a second entry keeps the wrapper from being stripped down to bin
		let (binary, extra) = if cfg!(windows) {
			(PathBuf::from("node.exe"), Path::new("node_modules").join("npm").join("package.json"))
		} else {
			(
				Path::new("bin").join("node"),
				Path::new("lib").join("node_modules").join("npm").join("package.json"),
			)
		};
		let bytes = _tarball(&[
			(&Path::new(&wrapper).join(&binary), b"node 26.13.1".as_slice()),
			(&Path::new(&wrapper).join(&extra), b"{}".as_slice()),
		]);
		let checksum = _sha256(&bytes);
		let archive_path = format!("/v26.13.1/{name}");
		Mock::given(method("GET"))
			.and(path("/index.json"))
			.respond_with(ResponseTemplate::new(200).set_body_json(json!([{ "version": "v26.13.1" }])))
			.mount(server)
			.await;
		Mock::given(method("GET"))
			.and(path("/v26.13.1/SHASUMS256.txt"))
			.respond_with(ResponseTemplate::new(200).set_body_string(format!("{checksum}  {name}\n")))
			.mount(server)
			.await;
		Mock::given(method("HEAD"))
			.and(path(&archive_path))
			.respond_with(ResponseTemplate::new(200).insert_header("content-length", bytes.len().to_string()))
			.mount(server)
			.await;
		Mock::given(method("GET"))
			.and(path(&archive_path))
			.respond_with(ResponseTemplate::new(200).set_body_bytes(bytes))
			.mount(server)
			.await;
		(archive_path, binary)
	}

	#[test]
	fn installs_node_release() {
		let runtime = tokio::runtime::Runtime::new().unwrap();
		let server = runtime.block_on(MockServer::start());
		let dist_url = server.uri();
		let (archive_path, binary) = runtime.block_on(_mock_node_release(&server));
		let binary_toml = _toml_path(&binary);
		let config = formatdoc! {r#"
		[tools]
		"core:node" = "26.13.1"
		"#};
		let fixture = Fixture::new(&config);
		let output = fixture.run(OP, &["install"], &[DEV, ("OUTPOST_NODE_DIST_URL", dist_url.as_str())]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		let stdout = String::from_utf8(output.stdout).unwrap();
		assert!(stdout.contains("core:node@v26.13.1"), "{stdout}");
		// the wrapper directory is stripped so the binary sits under the install path
		let installed = fixture.config_dir.join("tools").join("core_node").join("26.13.1").join(&binary);
		assert_eq!(std::fs::read(&installed).unwrap(), b"node 26.13.1".as_slice());
		// the binary is indexed and a shim is generated for it
		let state = fixture.state();
		let install_path_toml = _toml_path(&PathBuf::from("core_node").join("26.13.1"));
		let expected_state = formatdoc! {r#"
		version = 1
		registered_paths = []

		[binaries.{install_path_toml}]
		search_paths = [""]
		binaries = [{binary_toml}]

		[[shims.node]]
		backend = "node"
		requested = "26.13.1"
		install_path = {install_path_toml}
		binary = {binary_toml}
		"#};
		assert_eq!(state, expected_state);
		let shim = if cfg!(windows) { "node.exe" } else { "node" };
		assert!(fixture.config_dir.join("shims").join(shim).exists());
		// the size is read before the download
		let requests = runtime.block_on(server.received_requests()).unwrap();
		let calls: Vec<String> = requests.iter().map(|request| format!("{} {}", request.method, request.url.path())).collect();
		let expected_calls = [
			"GET /index.json".to_owned(),
			"GET /v26.13.1/SHASUMS256.txt".to_owned(),
			format!("HEAD {archive_path}"),
			format!("GET {archive_path}"),
		];
		assert_eq!(calls, expected_calls);
	}
}

mod npm {
	use super::*;

	#[test]
	fn installs_resolved_tools_when_others_fail() {
		let runtime = tokio::runtime::Runtime::new().unwrap();
		let server = runtime.block_on(MockServer::start());
		let server_url = server.uri();
		runtime.block_on(node::_mock_node_release(&server));
		let (_, binary) = runtime.block_on(_mock_release(&server, "1.0.0"));
		let config = indoc! {r#"
		[tools]
		"core:node" = "26.13.1"
		"npm:tool" = "1.0.0"
		"#};
		// the server has no node 99
		let dev_config = formatdoc! {r#"
		[tools]
		"core:node" = "99"
		"github:owner/repo" = {{ version = "=1.0.0", api_url = "{server_url}" }}
		"npm:other" = "1.0.0"
		"#};
		let fixture = Fixture::new(config).with_env("dev", &dev_config);
		let output = fixture.run(OP, &["install"], &[DEV, ("OUTPOST_NODE_DIST_URL", server_url.as_str())]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(!output.status.success(), "{stderr}");
		let errors = [
			"core:node@99: no node release found matching version '99'",
			"npm:other@1.0.0: skipped because core:node@99 failed to resolve",
			"npm:tool@1.0.0: npm not found at", // the mock archive has no npm-cli.js
			"failed to resolve 3 tool(s)",
		];
		for error in errors {
			assert!(stderr.contains(error), "{error}:\n{stderr}");
		}
		let stdout = String::from_utf8(output.stdout).unwrap();
		for tool in ["core:node@v26.13.1", "github:owner/repo@v1.0.0"] {
			assert!(stdout.contains(tool), "{tool}:\n{stdout}");
		}
		for (lock, backend) in [(fixture.lock(), "node"), (fixture.env_lock("dev"), "github")] {
			assert_eq!(lock.matches("[[tool]]").count(), 1, "{lock}");
			assert!(lock.contains(&format!(r#"backend = "{backend}""#)), "{lock}");
		}
		for shim in [if cfg!(windows) { "node.exe" } else { "node" }, binary] {
			assert!(fixture.config_dir.join("shims").join(shim).exists(), "{shim}");
		}
	}
}

mod python {
	use super::*;

	pub(super) async fn _mock_python_release(server: &MockServer) -> (&'static str, PathBuf, &'static str) {
		// install-only archives put every file under a top-level python directory
		let (binary, extra, shim) = if cfg!(windows) {
			(PathBuf::from("python.exe"), Path::new("Lib").join("os.py"), "python.exe")
		} else {
			(Path::new("bin").join("python3"), Path::new("lib").join("python3.13").join("os.py"), "python3")
		};
		let python = Path::new("python");
		let bytes = _tarball(&[(&python.join(&binary), b"python 3.13.5".as_slice()), (&python.join(&extra), b"".as_slice())]);
		let checksum = _sha256(&bytes);
		let archive_path = "/20261124/cpython-3.13.5+20261124-install_only_stripped.tar.gz";
		// the entry names this host the way python-build-standalone does
		let os = match std::env::consts::OS {
			"macos" => "darwin",
			os => os,
		};
		let arch = match std::env::consts::ARCH {
			"x86" => "i686",
			arch => arch,
		};
		let libc = if cfg!(target_env = "gnu") {
			"gnu"
		} else if cfg!(target_env = "musl") {
			"musl"
		} else {
			"none"
		};
		let metadata = json!({
			"cpython-3.13.5-host": {
				"name": "cpython",
				"arch": { "family": arch, "variant": null },
				"os": os,
				"libc": libc,
				"major": 3,
				"minor": 13,
				"patch": 5,
				"prerelease": "",
				"url": format!("{}{archive_path}", server.uri()),
				"sha256": checksum,
				"variant": null,
				"build": "20261124",
			},
		});
		Mock::given(method("GET"))
			.and(path("/download-metadata.json"))
			.respond_with(ResponseTemplate::new(200).set_body_json(metadata))
			.mount(server)
			.await;
		Mock::given(method("HEAD"))
			.and(path(archive_path))
			.respond_with(ResponseTemplate::new(200).insert_header("content-length", bytes.len().to_string()))
			.mount(server)
			.await;
		Mock::given(method("GET"))
			.and(path(archive_path))
			.respond_with(ResponseTemplate::new(200).set_body_bytes(bytes))
			.mount(server)
			.await;
		(archive_path, binary, shim)
	}

	#[test]
	fn installs_python_release() {
		let runtime = tokio::runtime::Runtime::new().unwrap();
		let server = runtime.block_on(MockServer::start());
		let metadata_url = format!("{}/download-metadata.json", server.uri());
		let (archive_path, binary, shim) = runtime.block_on(_mock_python_release(&server));
		let binary_toml = _toml_path(&binary);
		let config = formatdoc! {r#"
		[tools]
		"core:python" = "3.13"
		"#};
		let fixture = Fixture::new(&config);
		let download_url = server.uri();
		let env = [
			DEV,
			("OUTPOST_PYTHON_METADATA_URL", metadata_url.as_str()),
			("OUTPOST_PYTHON_DOWNLOAD_URL", download_url.as_str()),
		];
		let output = fixture.run(OP, &["install"], &env);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		let stdout = String::from_utf8(output.stdout).unwrap();
		assert!(stdout.contains("core:python@3.13.5"), "{stdout}");
		// the python directory is stripped so the binary sits under the install path
		let installed = fixture.config_dir.join("tools").join("core_python").join("3.13.5+20261124").join(&binary);
		assert_eq!(std::fs::read(&installed).unwrap(), b"python 3.13.5".as_slice());
		// the binary is indexed and a shim is generated for it
		let state = fixture.state();
		let install_path_toml = _toml_path(&PathBuf::from("core_python").join("3.13.5+20261124"));
		let shim_name = shim.trim_end_matches(".exe");
		let expected_state = formatdoc! {r#"
		version = 1
		registered_paths = []

		[binaries.{install_path_toml}]
		search_paths = [""]
		binaries = [{binary_toml}]

		[[shims.{shim_name}]]
		backend = "python"
		variant = ""
		x86_64_level = "v1"
		requested = "3.13"
		install_path = {install_path_toml}
		binary = {binary_toml}
		"#};
		assert_eq!(state, expected_state);
		assert!(fixture.config_dir.join("shims").join(shim).exists());
		// the size is read before the download
		let requests = runtime.block_on(server.received_requests()).unwrap();
		let calls: Vec<String> = requests.iter().map(|request| format!("{} {}", request.method, request.url.path())).collect();
		let expected_calls = [
			"GET /download-metadata.json".to_owned(),
			format!("HEAD {archive_path}"),
			format!("GET {archive_path}"),
		];
		assert_eq!(calls, expected_calls);
	}
}

mod pypi {
	use super::*;

	#[test]
	fn installs_uv_and_python_before_pypi_tools() {
		let runtime = tokio::runtime::Runtime::new().unwrap();
		let server = runtime.block_on(MockServer::start());
		let server_url = server.uri();
		let metadata_url = format!("{server_url}/download-metadata.json");
		runtime.block_on(python::_mock_python_release(&server));
		let (mut release, bytes, asset, _) = _release_data(&server, "0.13.7");
		let archive_path = format!("/astral-sh/uv/releases/download/v0.13.7/{asset}");
		release["assets"][0]["browser_download_url"] = json!(format!("{server_url}{archive_path}"));
		runtime.block_on(async {
			Mock::given(method("GET"))
				.and(path("/repos/astral-sh/uv/releases/latest"))
				.respond_with(ResponseTemplate::new(200).set_body_json(release))
				.mount(&server)
				.await;
			Mock::given(method("GET"))
				.and(path(archive_path))
				.respond_with(ResponseTemplate::new(200).set_body_bytes(bytes))
				.mount(&server)
				.await;
		});
		let without_uv = indoc! {r#"
		[tools]
		"pypi:tool" = "1.0"
		"#};
		let without_python = formatdoc! {r#"
		{without_uv}
		"github:astral-sh/uv" = {{ version = "latest", api_url = "{server_url}" }}
		"#};
		let complete = formatdoc! {r#"
		{without_python}
		"core:python" = "3.13"
		"#};
		let fixture = Fixture::new("");
		let vars = [
			("OUTPOST_PYTHON_METADATA_URL", metadata_url.as_str()),
			("OUTPOST_PYTHON_DOWNLOAD_URL", server_url.as_str()),
		];
		#[rustfmt::skip]
		let cases = [
			(without_uv, "", "pypi tools need uv, add 'github:astral-sh/uv' to the config"),
			(&without_python, "github:astral-sh/uv@v0.13.7", "pypi tools need python, add 'core:python' to the config"),
			// the mock archive has no uv binary
			(&complete, "core:python@3.13.5", "pypi:tool@1.0: uv not found at"),
		];
		for (config, installed, error) in cases {
			std::fs::write(fixture.config_dir.join("outpost.toml"), config).unwrap();
			let output = fixture.run(OP, &["install"], &vars);
			let stdout = String::from_utf8(output.stdout).unwrap();
			let stderr = String::from_utf8(output.stderr).unwrap();
			assert!(!output.status.success(), "{config}:\n{stderr}");
			assert!(stdout.contains(installed), "{config}:\n{stdout}");
			assert!(stderr.contains(error), "{config}:\n{stderr}");
		}
	}

	#[test]
	fn resolves_pypi_tool_again_when_python_changes() {
		let config = indoc! {r#"
		[tools]
		"core:python" = "3.14"
		"pypi:tool" = "1.0"
		"#};
		let lock = |python_version: &str| {
			formatdoc! {r#"
			version = 1

			[[tool]]
			backend = "python"
			variant = ""
			x86_64_level = "v1"
			requested = "3.14"
			version = "3.14.10"
			build = "20261124"

			[[tool]]
			backend = "pypi"
			git = ""
			index = ""
			name = "tool"
			extras = []
			requested = "1.0"
			version = "1.0.0"
			python_version = "{python_version}"

			[tool.pypi_packages]
			"tool==1.0.0" = ["sha256:aa"]
			"#}
		};
		for (python_version, error) in [("3.14", "pypi:tool@1.0.0: pypi tools need uv"), ("3.13", "pypi:tool@1.0: pypi tools need uv")] {
			let fixture = Fixture::new(config).with_lock(&lock(python_version));
			std::fs::create_dir_all(fixture.config_dir.join("tools").join("core_python").join("3.14.10+20261124")).unwrap();
			let output = fixture.run(OP, &["install"], &[]);
			let stderr = String::from_utf8(output.stderr).unwrap();
			assert!(!output.status.success(), "{python_version}:\n{stderr}");
			assert!(stderr.contains(error), "{python_version}:\n{stderr}");
		}
	}
}

mod lock {
	use super::*;

	#[test]
	fn reinstalls_from_locked_resolution() {
		let runtime = tokio::runtime::Runtime::new().unwrap();
		let server = runtime.block_on(MockServer::start());
		let api_url = server.uri();
		let (asset, binary) = runtime.block_on(_mock_release(&server, "1.0.0"));
		let config = formatdoc! {r#"
		[tools]
		"github:owner/repo" = {{ version = "latest", api_url = "{api_url}" }}
		"#};
		let fixture = Fixture::new(&config);
		let first = fixture.run(OP, &["install"], &[DEV]);
		assert!(first.status.success(), "{}", String::from_utf8_lossy(&first.stderr));
		let installed = fixture.config_dir.join("tools").join(_install_path(&api_url, "owner_repo", "1.0.0"));
		std::fs::remove_dir_all(&installed).unwrap();
		// without the cache only the lock knows the release
		std::fs::remove_dir_all(fixture.config_dir.join("resolutions")).unwrap();
		let second = fixture.run(OP, &["install"], &[DEV]);
		assert!(second.status.success(), "{}", String::from_utf8_lossy(&second.stderr));
		assert_eq!(std::fs::read(installed.join(binary)).unwrap(), b"binary 1.0.0".as_slice());
		let requests = runtime.block_on(server.received_requests()).unwrap();
		let paths: Vec<String> = requests.iter().map(|request| request.url.path().to_owned()).collect();
		// the second install downloads the locked asset without resolving latest again
		assert_eq!(paths, vec![
			"/repos/owner/repo/releases/latest".to_owned(),
			format!("/owner/repo/releases/download/v1.0.0/{asset}"),
			format!("/owner/repo/releases/download/v1.0.0/{asset}"),
		]);
	}

	#[test]
	fn rejects_download_differing_from_locked_resolution() {
		let runtime = tokio::runtime::Runtime::new().unwrap();
		let server = runtime.block_on(MockServer::start());
		let api_url = server.uri();
		runtime.block_on(_mock_release(&server, "1.0.0"));
		let config = formatdoc! {r#"
		[tools]
		"github:owner/repo" = {{ version = "=1.0.0", api_url = "{api_url}" }}
		"#};
		let fixture = Fixture::new(&config);
		let first = fixture.run(OP, &["install"], &[DEV]);
		assert!(first.status.success(), "{}", String::from_utf8_lossy(&first.stderr));
		let installed = fixture.config_dir.join("tools").join(_install_path(&api_url, "owner_repo", "1.0.0"));
		std::fs::remove_dir_all(&installed).unwrap();
		let (_, bytes, _, _) = _release_data(&server, "1.0.0");
		let (sha256, other) = (_sha256(&bytes), "0".repeat(64));
		let lock = fixture.lock().replace(&sha256, &other);
		let fixture = fixture.with_lock(&lock);
		// the download no longer matches the lock, so nothing is installed
		let second = fixture.run(OP, &["install"], &[DEV]);
		let stderr = String::from_utf8(second.stderr).unwrap();
		assert!(!second.status.success(), "{stderr}");
		assert!(stderr.contains(&format!("expected {other}, got {sha256}")), "{stderr}");
		assert!(!installed.exists());
	}

	#[test]
	fn prunes_the_dropped_tool_from_the_base_lock() {
		let runtime = tokio::runtime::Runtime::new().unwrap();
		let server = runtime.block_on(MockServer::start());
		let api_url = server.uri();
		runtime.block_on(_mock_release(&server, "1.0.0"));
		let config = formatdoc! {r#"
		[tools]
		"github:owner/repo" = {{ version = "=1.0.0", api_url = "{api_url}" }}
		"#};
		let fixture = Fixture::new(&config).with_env("dev", &config);
		let first = fixture.run(OP, &["install"], &[DEV]);
		let stderr = String::from_utf8(first.stderr).unwrap();
		assert!(first.status.success(), "{stderr}");
		let config_dir = std::fs::canonicalize(&fixture.config_dir).unwrap();
		let base_path = config_dir.join("outpost.lock").display().to_string();
		let dev_path = config_dir.join("outpost.dev.lock").display().to_string();
		let expected = formatdoc! {"
		updated {dev_path}
		  + github:owner/repo@=1.0.0 ({api_url}/) (v1.0.0)
		updated {base_path}
		  + github:owner/repo@=1.0.0 ({api_url}/) (v1.0.0)
		"};
		assert_eq!(stderr, expected);
		let dev_lock = fixture.env_lock("dev");
		std::fs::write(fixture.config_dir.join("outpost.toml"), "").unwrap();
		// nothing is installed so this also checks that a run without installs still prunes
		let second = fixture.run(OP, &["install"], &[DEV]);
		let stderr = String::from_utf8(second.stderr).unwrap();
		assert!(second.status.success(), "{stderr}");
		let expected = formatdoc! {"
		updated {base_path}
		  - github:owner/repo@=1.0.0 ({api_url}/) (v1.0.0)
		"};
		assert_eq!(stderr, expected);
		let lock = fixture.lock();
		assert!(!lock.contains("[[tool]]"), "{lock}");
		assert_eq!(fixture.env_lock("dev"), dev_lock);
	}

	#[test]
	fn leaves_the_dev_lock_untouched_when_installing_for_prod() {
		let runtime = tokio::runtime::Runtime::new().unwrap();
		let server = runtime.block_on(MockServer::start());
		let api_url = server.uri();
		runtime.block_on(_mock_release(&server, "1.0.0"));
		let config = formatdoc! {r#"
		[tools]
		"github:owner/repo" = {{ version = "=1.0.0", api_url = "{api_url}" }}
		"#};
		let fixture = Fixture::new("").with_env("dev", &config);
		let first = fixture.run(OP, &["install"], &[DEV]);
		assert!(first.status.success(), "{}", String::from_utf8_lossy(&first.stderr));
		let dev_lock = fixture.env_lock("dev");
		// the prod run does not load the dev config so it never prunes the dev lock
		let second = fixture.run(OP, &["install"], &[("OUTPOST_ENV", "prod")]);
		assert!(second.status.success(), "{}", String::from_utf8_lossy(&second.stderr));
		assert_eq!(fixture.env_lock("dev"), dev_lock);
	}

	#[test]
	fn leaves_registered_configs_untouched() {
		let runtime = tokio::runtime::Runtime::new().unwrap();
		let server = runtime.block_on(MockServer::start());
		let api_url = server.uri();
		let (asset, _) = runtime.block_on(_mock_release(&server, "1.0.0"));
		runtime.block_on(_mock_release(&server, "2.0.0"));
		let config = formatdoc! {r#"
		[tools]
		"github:owner/repo" = {{ version = "=1.0.0", api_url = "{api_url}" }}
		"#};
		let registered_config = formatdoc! {r#"
		[tools]
		"github:owner/repo" = {{ version = "=2.0.0", api_url = "{api_url}" }}
		"#};
		// the stale entry is no longer requested by the registered config
		let registered_lock = indoc! {r#"
		version = 1

		[[tool]]
		backend = "github"
		api_url = ""
		full_name = "owner/gone"
		lane = ""
		requested = "1.0.0"
		tag_name = "v1.0.0"
		"#};
		let fixture = Fixture::new(&config);
		let project = fixture.dir.path().join("registered");
		std::fs::create_dir_all(&project).unwrap();
		std::fs::write(project.join("outpost.toml"), registered_config).unwrap();
		std::fs::write(project.join("outpost.lock"), registered_lock).unwrap();
		let registered = std::fs::canonicalize(project.join("outpost.toml")).unwrap();
		let fixture = fixture.with_state(&format!("version = 1\nregistered_paths = [{registered:?}]\n"));
		let output = fixture.run(OP, &["install"], &[DEV]);
		assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
		// only the system config's tool is resolved and downloaded
		let requests = runtime.block_on(server.received_requests()).unwrap();
		let paths: Vec<String> = requests.iter().map(|request| request.url.path().to_owned()).collect();
		assert_eq!(paths, vec![
			"/repos/owner/repo/releases/tags/1.0.0".to_owned(),
			format!("/owner/repo/releases/download/v1.0.0/{asset}")
		]);
		// the registered lock is neither pinned nor pruned
		assert_eq!(std::fs::read_to_string(project.join("outpost.lock")).unwrap(), registered_lock);
	}
}

mod resolution_cache {
	use regex::regex;

	use super::*;

	fn _expire_resolution_cache(path: &Path) {
		let cache = std::fs::read_to_string(path).unwrap();
		let cache = regex!(r"(?m)^resolved_at = \d+$").replace_all(&cache, "resolved_at = 0");
		std::fs::write(path, cache.as_bytes()).unwrap();
	}

	#[test]
	fn reinstalls_from_cached_resolution() {
		let runtime = tokio::runtime::Runtime::new().unwrap();
		for (requested, resolution_path) in [
			("=1.0.0", "/repos/owner/repo/releases/tags/1.0.0"),
			("latest", "/repos/owner/repo/releases/latest"),
			("1", "/repos/owner/repo/releases"),
		] {
			let server = runtime.block_on(MockServer::start());
			let api_url = server.uri();
			let (asset, binary) = runtime.block_on(_mock_release(&server, "1.0.0"));
			let config = formatdoc! {r#"
			[tools]
			"github:owner/repo" = {{ version = "{requested}", api_url = "{api_url}" }}
			"#};
			let fixture = Fixture::new(&config);
			// the first install resolves and downloads
			let first = fixture.run(OP, &["install"], &[DEV]);
			assert!(first.status.success(), "{}", String::from_utf8_lossy(&first.stderr));
			let install_path = _install_path(&api_url, "owner_repo", "1.0.0");
			let installed = fixture.config_dir.join("tools").join(&install_path);
			std::fs::remove_dir_all(&installed).unwrap();
			fixture.forget_lock();
			// the second install reuses the cached resolution and downloads again
			let second = fixture.run(OP, &["install"], &[DEV]);
			assert!(second.status.success(), "{}", String::from_utf8_lossy(&second.stderr));
			assert_eq!(std::fs::read(installed.join(binary)).unwrap(), b"binary 1.0.0".as_slice());
			let requests = runtime.block_on(server.received_requests()).unwrap();
			let paths: Vec<String> = requests.iter().map(|request| request.url.path().to_owned()).collect();
			// resolve once and download twice for every version form
			assert_eq!(
				paths,
				vec![
					resolution_path.to_owned(),
					format!("/owner/repo/releases/download/v1.0.0/{asset}"),
					format!("/owner/repo/releases/download/v1.0.0/{asset}"),
				],
				"{requested}"
			);
		}
	}

	#[test]
	fn refreshes_stale_resolutions() {
		let runtime = tokio::runtime::Runtime::new().unwrap();
		for (requested, resolution_path) in [
			("=1.0.0", "/repos/owner/repo/releases/tags/1.0.0"),
			("latest", "/repos/owner/repo/releases/latest"),
			("1", "/repos/owner/repo/releases"),
		] {
			let server = runtime.block_on(MockServer::start());
			let api_url = server.uri();
			let (asset, binary) = runtime.block_on(_mock_release(&server, "1.0.0"));
			let config = formatdoc! {r#"
			[tools]
			"github:owner/repo" = {{ version = "{requested}", api_url = "{api_url}" }}
			"#};
			let fixture = Fixture::new(&config);
			// the first install writes the cache
			let first = fixture.run(OP, &["install"], &[DEV]);
			assert!(first.status.success(), "{}", String::from_utf8_lossy(&first.stderr));
			let cache_path = fixture
				.config_dir
				.join("resolutions")
				.join(_install_path(&api_url, "owner_repo", "").with_extension("toml"));
			_expire_resolution_cache(&cache_path);
			assert!(std::fs::read_to_string(&cache_path).unwrap().contains("resolved_at = 0"));
			let installed = fixture.config_dir.join("tools").join(_install_path(&api_url, "owner_repo", "1.0.0"));
			std::fs::remove_dir_all(&installed).unwrap();
			fixture.forget_lock();
			// the expired entry forces a new resolution
			let second = fixture.run(OP, &["install"], &[DEV]);
			assert!(second.status.success(), "{}", String::from_utf8_lossy(&second.stderr));
			assert_eq!(std::fs::read(installed.join(binary)).unwrap(), b"binary 1.0.0".as_slice());
			assert!(!std::fs::read_to_string(&cache_path).unwrap().contains("resolved_at = 0"));
			std::fs::remove_dir_all(&installed).unwrap();
			fixture.forget_lock();
			// the refreshed entry serves the third install
			let third = fixture.run(OP, &["install"], &[DEV]);
			assert!(third.status.success(), "{}", String::from_utf8_lossy(&third.stderr));
			assert_eq!(std::fs::read(installed.join(binary)).unwrap(), b"binary 1.0.0".as_slice());
			let requests = runtime.block_on(server.received_requests()).unwrap();
			let mut paths: Vec<String> = requests.iter().map(|request| request.url.path().to_owned()).collect();
			paths.sort();
			// the stale entry refreshes once and every install downloads
			assert_eq!(paths, vec![
				format!("/owner/repo/releases/download/v1.0.0/{asset}"),
				format!("/owner/repo/releases/download/v1.0.0/{asset}"),
				format!("/owner/repo/releases/download/v1.0.0/{asset}"),
				resolution_path.to_owned(),
				resolution_path.to_owned(),
			]);
		}
	}

	#[test]
	fn combines_cached_and_fresh_resolutions() {
		let runtime = tokio::runtime::Runtime::new().unwrap();
		let server = runtime.block_on(MockServer::start());
		let api_url = server.uri();
		let (asset, binary) = runtime.block_on(_mock_release(&server, "1.0.0"));
		runtime.block_on(_mock_release(&server, "2.0.0"));
		let one = formatdoc! {r#"
		[tools]
		"github:owner/repo" = {{ version = "=1.0.0", api_url = "{api_url}" }}
		"#};
		let two = formatdoc! {r#"
		[tools]
		"github:owner/repo" = {{ version = "=2.0.0", api_url = "{api_url}" }}
		"#};
		let fixture = Fixture::new(&one);
		// the first install caches 1.0.0
		let first = fixture.run(OP, &["install"], &[DEV]);
		assert!(first.status.success(), "{}", String::from_utf8_lossy(&first.stderr));
		std::fs::write(fixture.config_dir.join("outpost.dev.toml"), two).unwrap();
		let one_installed = fixture.config_dir.join("tools").join(_install_path(&api_url, "owner_repo", "1.0.0"));
		std::fs::remove_dir_all(&one_installed).unwrap();
		fixture.forget_lock();
		// the second install reuses 1.0.0 and resolves 2.0.0
		let second = fixture.run(OP, &["install"], &[DEV]);
		assert!(second.status.success(), "{}", String::from_utf8_lossy(&second.stderr));
		let tools = fixture.config_dir.join("tools");
		let one_installed = tools.join(_install_path(&api_url, "owner_repo", "1.0.0"));
		let two_installed = tools.join(_install_path(&api_url, "owner_repo", "2.0.0"));
		assert_eq!(std::fs::read(one_installed.join(binary)).unwrap(), b"binary 1.0.0".as_slice());
		assert_eq!(std::fs::read(two_installed.join(binary)).unwrap(), b"binary 2.0.0".as_slice());
		std::fs::remove_dir_all(&one_installed).unwrap();
		std::fs::remove_dir_all(&two_installed).unwrap();
		fixture.forget_lock();
		// the third install reuses both entries from one cache file
		let third = fixture.run(OP, &["install"], &[DEV]);
		assert!(third.status.success(), "{}", String::from_utf8_lossy(&third.stderr));
		assert_eq!(std::fs::read(one_installed.join(binary)).unwrap(), b"binary 1.0.0".as_slice());
		assert_eq!(std::fs::read(two_installed.join(binary)).unwrap(), b"binary 2.0.0".as_slice());
		let requests = runtime.block_on(server.received_requests()).unwrap();
		let mut paths: Vec<String> = requests.iter().map(|request| request.url.path().to_owned()).collect();
		paths.sort();
		// each version resolves once and downloads on every install
		assert_eq!(paths, vec![
			format!("/owner/repo/releases/download/v1.0.0/{asset}"),
			format!("/owner/repo/releases/download/v1.0.0/{asset}"),
			format!("/owner/repo/releases/download/v1.0.0/{asset}"),
			format!("/owner/repo/releases/download/v2.0.0/{asset}"),
			format!("/owner/repo/releases/download/v2.0.0/{asset}"),
			"/repos/owner/repo/releases/tags/1.0.0".to_owned(),
			"/repos/owner/repo/releases/tags/2.0.0".to_owned(),
		]);
	}

	#[test]
	fn recovers_from_corrupted_cache() {
		let runtime = tokio::runtime::Runtime::new().unwrap();
		let server = runtime.block_on(MockServer::start());
		let api_url = server.uri();
		let (asset, binary) = runtime.block_on(_mock_release(&server, "1.0.0"));
		let config = formatdoc! {r#"
		[tools]
		"github:owner/repo" = {{ version = "=1.0.0", api_url = "{api_url}" }}
		"#};
		let fixture = Fixture::new(&config);
		// the first install writes the cache
		let first = fixture.run(OP, &["install"], &[DEV]);
		assert!(first.status.success(), "{}", String::from_utf8_lossy(&first.stderr));
		let cache_path = fixture
			.config_dir
			.join("resolutions")
			.join(_install_path(&api_url, "owner_repo", "").with_extension("toml"));
		assert!(cache_path.is_file());
		std::fs::write(&cache_path, "not toml").unwrap();
		let installed = fixture.config_dir.join("tools").join(_install_path(&api_url, "owner_repo", "1.0.0"));
		std::fs::remove_dir_all(&installed).unwrap();
		fixture.forget_lock();
		// corruption forces a new resolution and rewrites the cache
		let second = fixture.run(OP, &["install"], &[DEV]);
		assert!(second.status.success(), "{}", String::from_utf8_lossy(&second.stderr));
		assert_eq!(std::fs::read(installed.join(binary)).unwrap(), b"binary 1.0.0".as_slice());
		std::fs::remove_dir_all(&installed).unwrap();
		fixture.forget_lock();
		// the repaired cache serves the third install
		let third = fixture.run(OP, &["install"], &[DEV]);
		assert!(third.status.success(), "{}", String::from_utf8_lossy(&third.stderr));
		assert_eq!(std::fs::read(installed.join(binary)).unwrap(), b"binary 1.0.0".as_slice());
		let requests = runtime.block_on(server.received_requests()).unwrap();
		let mut paths: Vec<String> = requests.iter().map(|request| request.url.path().to_owned()).collect();
		paths.sort();
		// three installs download three times and resolve twice
		assert_eq!(paths, vec![
			format!("/owner/repo/releases/download/v1.0.0/{asset}"),
			format!("/owner/repo/releases/download/v1.0.0/{asset}"),
			format!("/owner/repo/releases/download/v1.0.0/{asset}"),
			"/repos/owner/repo/releases/tags/1.0.0".to_owned(),
			"/repos/owner/repo/releases/tags/1.0.0".to_owned(),
		]);
	}
}

mod expose {
	use super::*;

	#[test]
	fn exposes_only_top_level_binaries() {
		let runtime = tokio::runtime::Runtime::new().unwrap();
		let server = runtime.block_on(MockServer::start());
		let api_url = server.uri();
		let (_, binary) = runtime.block_on(_mock_release(&server, "1.0.0"));
		let helper = if cfg!(windows) { "helper.exe" } else { "helper" };
		let install_path = _install_path(&api_url, "owner_repo", "1.0.0");
		let config = formatdoc! {r#"
		[tools]
		"github:owner/repo" = {{ version = "=1.0.0", api_url = "{api_url}", expose = ["*"] }}
		"#};
		let fixture = Fixture::new(&config);
		let output = fixture.run(OP, &["install"], &[DEV]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		// `*` does not cross `/`, so the nested helper stays hidden
		let state = fixture.state();
		let install_path_toml = _toml_path(&install_path);
		let expected = formatdoc! {r#"
		version = 1
		registered_paths = []

		[binaries.{install_path_toml}]
		search_paths = [""]
		expose = ["*"]
		binaries = ["{binary}"]

		[[shims.tool]]
		backend = "github"
		api_url = "{api_url}/"
		full_name = "owner/repo"
		lane = ""
		requested = "=1.0.0"
		install_path = {install_path_toml}
		binary = "{binary}"
		"#};
		assert_eq!(state, expected);
		assert!(fixture.config_dir.join("shims").join(binary).exists());
		assert!(!fixture.config_dir.join("shims").join(helper).exists());
	}

	#[test]
	fn exposes_nested_binaries() {
		let runtime = tokio::runtime::Runtime::new().unwrap();
		let server = runtime.block_on(MockServer::start());
		let api_url = server.uri();
		let (_, binary) = runtime.block_on(_mock_release(&server, "1.0.0"));
		let helper = if cfg!(windows) { "helper.exe" } else { "helper" };
		let install_path = _install_path(&api_url, "owner_repo", "1.0.0");
		let config = formatdoc! {r#"
		[tools]
		"github:owner/repo" = {{ version = "=1.0.0", api_url = "{api_url}", expose = ["**/{helper}"] }}
		"#};
		let fixture = Fixture::new(&config);
		let output = fixture.run(OP, &["install"], &[DEV]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		// '**' crosses '/', so the nested helper is exposed and the tool is not
		let state = fixture.state();
		let install_path_toml = _toml_path(&install_path);
		let nested_binary = _toml_path(&Path::new("bin").join(helper));
		let expected = formatdoc! {r#"
		version = 1
		registered_paths = []

		[binaries.{install_path_toml}]
		search_paths = [""]
		expose = ["**/{helper}"]
		binaries = [{nested_binary}]

		[[shims.helper]]
		backend = "github"
		api_url = "{api_url}/"
		full_name = "owner/repo"
		lane = ""
		requested = "=1.0.0"
		install_path = {install_path_toml}
		binary = {nested_binary}
		"#};
		assert_eq!(state, expected);
		assert!(fixture.config_dir.join("shims").join(helper).exists());
		assert!(!fixture.config_dir.join("shims").join(binary).exists());
	}

	#[test]
	fn exposes_binaries_from_every_request() {
		let runtime = tokio::runtime::Runtime::new().unwrap();
		let server = runtime.block_on(MockServer::start());
		let api_url = server.uri();
		let (_, binary) = runtime.block_on(_mock_release(&server, "1.0.0"));
		let helper = if cfg!(windows) { "helper.exe" } else { "helper" };
		let install_path = _install_path(&api_url, "owner_repo", "1.0.0");
		// both requests resolve to the same artifact
		let config = formatdoc! {r#"
		[tools]
		"github:owner/repo" = {{ version = "=1.0.0", api_url = "{api_url}", expose = ["{binary}"] }}
		"#};
		let env = formatdoc! {r#"
		[tools]
		"github:owner/repo" = {{ version = "v1.0.0", api_url = "{api_url}", expose = ["bin/{helper}"] }}
		"#};
		let fixture = Fixture::new(&config).with_env("dev", &env);
		let output = fixture.run(OP, &["install"], &[DEV]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		// both allowlists apply to the shared artifact
		let state = fixture.state();
		let install_path_toml = _toml_path(&install_path);
		let nested_binary = _toml_path(&Path::new("bin").join(helper));
		let expected = formatdoc! {r#"
		version = 1
		registered_paths = []

		[binaries.{install_path_toml}]
		search_paths = [""]
		expose = [
		 "bin/{helper}",
		 "{binary}",
		]
		binaries = [
		 "{binary}",
		 {nested_binary},
		]

		[[shims.helper]]
		backend = "github"
		api_url = "{api_url}/"
		full_name = "owner/repo"
		lane = ""
		requested = "=v1.0.0"
		install_path = {install_path_toml}
		binary = {nested_binary}

		[[shims.helper]]
		backend = "github"
		api_url = "{api_url}/"
		full_name = "owner/repo"
		lane = ""
		requested = "=1.0.0"
		install_path = {install_path_toml}
		binary = {nested_binary}

		[[shims.tool]]
		backend = "github"
		api_url = "{api_url}/"
		full_name = "owner/repo"
		lane = ""
		requested = "=v1.0.0"
		install_path = {install_path_toml}
		binary = "{binary}"

		[[shims.tool]]
		backend = "github"
		api_url = "{api_url}/"
		full_name = "owner/repo"
		lane = ""
		requested = "=1.0.0"
		install_path = {install_path_toml}
		binary = "{binary}"
		"#};
		assert_eq!(state, expected);
		assert!(fixture.config_dir.join("shims").join(binary).exists());
		assert!(fixture.config_dir.join("shims").join(helper).exists());
	}

	#[test]
	fn exposes_listed_binaries_after_narrowing() {
		let runtime = tokio::runtime::Runtime::new().unwrap();
		let server = runtime.block_on(MockServer::start());
		let api_url = server.uri();
		let (_, binary) = runtime.block_on(_mock_release(&server, "1.0.0"));
		let install_path = _install_path(&api_url, "owner_repo", "1.0.0");
		let initial = formatdoc! {r#"
		[tools]
		"github:owner/repo" = {{ version = "=1.0.0", api_url = "{api_url}" }}
		"#};
		let fixture = Fixture::new(&initial);
		let output = fixture.run(OP, &["install"], &[DEV]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		// narrowing the list reindexes the installed tool without installing it again
		let config = formatdoc! {r#"
		[tools]
		"github:owner/repo" = {{ version = "=1.0.0", api_url = "{api_url}", expose = ["{binary}"] }}
		"#};
		std::fs::write(fixture.config_dir.join("outpost.toml"), config).unwrap();
		let output = fixture.run(OP, &["install"], &[DEV]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		let state = fixture.state();
		let install_path_toml = _toml_path(&install_path);
		let expected = formatdoc! {r#"
		version = 1
		registered_paths = []

		[binaries.{install_path_toml}]
		search_paths = [""]
		expose = ["{binary}"]
		binaries = ["{binary}"]

		[[shims.tool]]
		backend = "github"
		api_url = "{api_url}/"
		full_name = "owner/repo"
		lane = ""
		requested = "=1.0.0"
		install_path = {install_path_toml}
		binary = "{binary}"
		"#};
		assert_eq!(state, expected);
	}
}

mod rename_shims {
	use super::*;

	#[test]
	fn installs_same_version_from_two_origins() {
		let runtime = tokio::runtime::Runtime::new().unwrap();
		let one_server = runtime.block_on(MockServer::start());
		let two_server = runtime.block_on(MockServer::start());
		let one_url = one_server.uri();
		let two_url = two_server.uri();
		let (asset, binary) = runtime.block_on(_mock_release(&one_server, "1.0.0"));
		runtime.block_on(_mock_release(&two_server, "1.0.0"));
		let one = formatdoc! {r#"
		[tools]
		"github:owner/repo" = {{ version = "=1.0.0", api_url = "{one_url}" }}
		"#};
		let two = formatdoc! {r#"
		[tools]
		"github:owner/repo" = {{ version = "=1.0.0", api_url = "{two_url}", rename_shims = {{ "tool*" = "tool-two", "**/helper*" = "helper-two" }} }}
		"#};
		let fixture = Fixture::new(&one).with_env("dev", &two);
		let output = fixture.run(OP, &["install"], &[DEV]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		// origins do not merge, so both artifacts are installed
		let stdout = String::from_utf8(output.stdout).unwrap();
		assert_eq!(stdout.lines().count(), 2, "{stdout}");
		assert!(stdout.contains("github:owner/repo@v1.0.0"), "{stdout}");
		let one_path = _install_path(&one_url, "owner_repo", "1.0.0");
		let two_path = _install_path(&two_url, "owner_repo", "1.0.0");
		let tools = fixture.config_dir.join("tools");
		assert_eq!(std::fs::read(tools.join(&one_path).join(binary)).unwrap(), b"binary 1.0.0".as_slice());
		assert_eq!(std::fs::read(tools.join(&two_path).join(binary)).unwrap(), b"binary 1.0.0".as_slice());
		// each config locks its own origin in its own lock
		for (lock, api_url) in [(fixture.lock(), &one_url), (fixture.env_lock("dev"), &two_url)] {
			assert_eq!(lock.matches("[[tool]]").count(), 1, "{lock}");
			let entry = formatdoc! {r#"
			api_url = "{api_url}/"
			full_name = "owner/repo"
			lane = ""
			requested = "=1.0.0"
			tag_name = "v1.0.0"
			"#};
			assert!(lock.contains(&entry), "{lock}");
		}
		let state = fixture.state();
		let (first_path, second_path) = if one_path < two_path {
			(&one_path, &two_path)
		} else {
			(&two_path, &one_path)
		};
		let first_path_toml = _toml_path(first_path);
		let second_path_toml = _toml_path(second_path);
		let one_path_toml = _toml_path(&one_path);
		let two_path_toml = _toml_path(&two_path);
		let helper = if cfg!(windows) { "helper.exe" } else { "helper" };
		let nested_binary = _toml_path(&Path::new("bin").join(helper));
		let expected = formatdoc! {r#"
		version = 1
		registered_paths = []

		[binaries.{first_path_toml}]
		search_paths = [""]
		binaries = [
		 "{binary}",
		 {nested_binary},
		]

		[binaries.{second_path_toml}]
		search_paths = [""]
		binaries = [
		 "{binary}",
		 {nested_binary},
		]

		[[shims.helper]]
		backend = "github"
		api_url = "{one_url}/"
		full_name = "owner/repo"
		lane = ""
		requested = "=1.0.0"
		install_path = {one_path_toml}
		binary = {nested_binary}

		[[shims.helper-two]]
		backend = "github"
		api_url = "{two_url}/"
		full_name = "owner/repo"
		lane = ""
		requested = "=1.0.0"
		install_path = {two_path_toml}
		binary = {nested_binary}

		[[shims.tool]]
		backend = "github"
		api_url = "{one_url}/"
		full_name = "owner/repo"
		lane = ""
		requested = "=1.0.0"
		install_path = {one_path_toml}
		binary = "{binary}"

		[[shims.tool-two]]
		backend = "github"
		api_url = "{two_url}/"
		full_name = "owner/repo"
		lane = ""
		requested = "=1.0.0"
		install_path = {two_path_toml}
		binary = "{binary}"
		"#};
		assert_eq!(state, expected);
		let suffix = if cfg!(windows) { ".exe" } else { "" };
		for name in ["tool", "tool-two", "helper", "helper-two"] {
			let path = fixture.config_dir.join("shims").join(format!("{name}{suffix}"));
			assert!(path.is_file(), "{}", path.display());
		}
		// each origin resolves and downloads its own artifact
		let mut paths: Vec<String> = runtime
			.block_on(one_server.received_requests())
			.unwrap()
			.iter()
			.map(|request| request.url.path().to_owned())
			.collect();
		paths.sort();
		assert_eq!(paths, vec![
			format!("/owner/repo/releases/download/v1.0.0/{asset}"),
			"/repos/owner/repo/releases/tags/1.0.0".to_owned(),
		]);
		let mut paths: Vec<String> = runtime
			.block_on(two_server.received_requests())
			.unwrap()
			.iter()
			.map(|request| request.url.path().to_owned())
			.collect();
		paths.sort();
		assert_eq!(paths, vec![
			format!("/owner/repo/releases/download/v1.0.0/{asset}"),
			"/repos/owner/repo/releases/tags/1.0.0".to_owned(),
		]);
	}

	#[test]
	fn rejects_two_origins_with_one_shim_name() {
		let runtime = tokio::runtime::Runtime::new().unwrap();
		let one_server = runtime.block_on(MockServer::start());
		let two_server = runtime.block_on(MockServer::start());
		let one_url = one_server.uri();
		let two_url = two_server.uri();
		let (_, binary) = runtime.block_on(_mock_release(&one_server, "1.0.0"));
		runtime.block_on(_mock_release(&two_server, "1.0.0"));
		let one = formatdoc! {r#"
		[tools]
		"github:owner/repo" = {{ version = "=1.0.0", api_url = "{one_url}" }}
		"#};
		let two = formatdoc! {r#"
		[tools]
		"github:owner/repo" = {{ version = "=1.0.0", api_url = "{two_url}" }}
		"#};
		let fixture = Fixture::new(&one).with_env("dev", &two);
		let output = fixture.run(OP, &["install"], &[DEV]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(!output.status.success(), "{stderr}");
		assert!(stderr.contains("conflicting binaries, cannot generate shims:"), "{stderr}");
		assert!(stderr.contains("tool"), "{stderr}");
		// the artifacts are installed even though the shim name conflicts
		let one_path = _install_path(&one_url, "owner_repo", "1.0.0");
		let two_path = _install_path(&two_url, "owner_repo", "1.0.0");
		let tools = fixture.config_dir.join("tools");
		assert_eq!(std::fs::read(tools.join(&one_path).join(binary)).unwrap(), b"binary 1.0.0".as_slice());
		assert_eq!(std::fs::read(tools.join(&two_path).join(binary)).unwrap(), b"binary 1.0.0".as_slice());
	}

	#[test]
	fn renames_shims_after_install() {
		let runtime = tokio::runtime::Runtime::new().unwrap();
		let server = runtime.block_on(MockServer::start());
		let api_url = server.uri();
		let (_, binary) = runtime.block_on(_mock_release(&server, "1.0.0"));
		let install_path = _install_path(&api_url, "owner_repo", "1.0.0");
		let initial = formatdoc! {r#"
		[tools]
		"github:owner/repo" = {{ version = "=1.0.0", api_url = "{api_url}" }}
		"#};
		let fixture = Fixture::new(&initial);
		let output = fixture.run(OP, &["install"], &[DEV]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		// renaming applies to the installed tool without installing it again
		let config = formatdoc! {r#"
		[tools]
		"github:owner/repo" = {{ version = "=1.0.0", api_url = "{api_url}", rename_shims = {{ "tool*" = "renamed" }} }}
		"#};
		std::fs::write(fixture.config_dir.join("outpost.toml"), config).unwrap();
		let output = fixture.run(OP, &["install"], &[DEV]);
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(output.status.success(), "{stderr}");
		let state = fixture.state();
		let install_path_toml = _toml_path(&install_path);
		let helper = if cfg!(windows) { "helper.exe" } else { "helper" };
		let nested_binary = _toml_path(&Path::new("bin").join(helper));
		let expected = formatdoc! {r#"
		version = 1
		registered_paths = []

		[binaries.{install_path_toml}]
		search_paths = [""]
		binaries = [
		 "{binary}",
		 {nested_binary},
		]

		[[shims.helper]]
		backend = "github"
		api_url = "{api_url}/"
		full_name = "owner/repo"
		lane = ""
		requested = "=1.0.0"
		install_path = {install_path_toml}
		binary = {nested_binary}

		[[shims.renamed]]
		backend = "github"
		api_url = "{api_url}/"
		full_name = "owner/repo"
		lane = ""
		requested = "=1.0.0"
		install_path = {install_path_toml}
		binary = "{binary}"
		"#};
		assert_eq!(state, expected);
		let renamed = if cfg!(windows) { "renamed.exe" } else { "renamed" };
		assert!(fixture.config_dir.join("shims").join(renamed).exists());
	}
}
