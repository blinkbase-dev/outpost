use indoc::formatdoc;
use wiremock::MockServer;

use crate::_fixtures::{_mock_github_release, _mock_node_release, _release_tarball, DEV, Fixture, OP};

#[test]
fn upgrades_named_or_all_tools() {
	let runtime = tokio::runtime::Runtime::new().unwrap();
	let server = runtime.block_on(MockServer::start());
	let server_url = server.uri();
	runtime.block_on(_mock_github_release(&server, "1.0.0", &_release_tarball("1.0.0")));
	runtime.block_on(_mock_node_release(&server));
	let config = formatdoc! {r#"
	[tools]
	"core:node" = "26"
	"github:owner/repo" = {{ version = "latest", api_url = "{server_url}" }}
	"#};
	let fixture = Fixture::new(&config);
	let env = [DEV, ("OUTPOST_NODE_DIST_URL", server_url.as_str())];
	let output = fixture.run(OP, &["install"], &env);
	assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
	let lock = fixture.lock();
	#[rustfmt::skip]
	let cases: [(&[&str], &str); 2] = [
		(&["upgrade", "core:node@25"], "'core:node@25' must not include a version, set it in the config instead\n"),
		(&["upgrade", "core:node", "core:python"], "'core:python' is not requested by the current config\n"),
	];
	for (args, error) in cases {
		let output = fixture.run(OP, args, &env);
		assert!(!output.status.success(), "{args:?}");
		assert_eq!(String::from_utf8(output.stderr).unwrap(), error);
	}
	assert_eq!(fixture.lock(), lock);
	// node is offline now, so the upgrade fails if it looks up more than the named tool
	runtime.block_on(server.reset());
	let asset = runtime.block_on(_mock_github_release(&server, "2.0.0", &_release_tarball("2.0.0")));
	// the cached resolution is still 1.0.0
	std::fs::remove_dir_all(fixture.config_dir.join("resolutions")).unwrap();
	let lock_path = std::fs::canonicalize(&fixture.config_dir).unwrap().join("outpost.lock").display().to_string();
	let expected = formatdoc! {"
	updated {lock_path}
	  ~ github:owner/repo@latest ({server_url}/) (v1.0.0 -> v2.0.0)
	"};
	let output = fixture.run(OP, &["upgrade", "github:owner/repo"], &env);
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(output.status.success(), "{stderr}");
	assert_eq!(stderr, expected);
	let lock = fixture.lock();
	runtime.block_on(_mock_node_release(&server));
	// nothing is newer, so the lock stays the same
	let output = fixture.run(OP, &["upgrade"], &env);
	let stderr = String::from_utf8(output.stderr).unwrap();
	assert!(output.status.success(), "{stderr}");
	assert_eq!(stderr, "");
	assert_eq!(fixture.lock(), lock);
	let requests = runtime.block_on(server.received_requests()).unwrap();
	let paths: Vec<String> = requests.iter().map(|request| request.url.path().to_owned()).collect();
	// the locked node is looked up again and the github tool comes from the cache
	assert_eq!(paths[..4], [
		"/repos/owner/repo/releases/latest".to_owned(),
		format!("/owner/repo/releases/download/v2.0.0/{asset}"),
		"/index.json".to_owned(),
		"/v26.13.1/SHASUMS256.txt".to_owned(),
	]);
}
