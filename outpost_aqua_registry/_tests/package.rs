use indoc::formatdoc;
use outpost_aqua_registry::{AquaArch, AquaOs};

use crate::_fixtures::asset;

#[test]
fn locates_assets() {
	let cases = [
		("forgejo_release", "o", "asset: a", "h.io/o/r/releases/download/cli%2Fv1/a", "a"), // forges other than github escape the slashes of a tag
		("gitea_release", "o", "asset: a", "h.io/o/r/releases/download/cli%2Fv1/a", "a"),
		("gitlab_release", "g/s", "asset: a/b", "h.io/g/s/r/-/releases/cli%2Fv1/downloads/a/b", "b"), // gitlab keeps the slashes of a group and an asset
		("github_archive", "o", "", "github.com/o/r/archive/refs/tags/cli/v1.tar.gz", "v1.tar.gz"),
		("github_content", "o", "path: bin/a", "raw.githubusercontent.com/o/r/cli/v1/bin/a", "a"),
		("github_release", "o", "asset: a", "github.com/o/r/releases/download/cli/v1/a", "a"),
		("http", "o", "url: https://h.io/{{.Version}}/a%20b", "h.io/cli/v1/a%20b", "a b"),
	];
	for (package_type, repo_owner, field, url, name) in cases {
		let package = formatdoc! {"
		type: {package_type}
		host: h.io
		repo_owner: {repo_owner}
		repo_name: r
		{field}
		"};
		let asset = asset(&package, "cli/v1", AquaOs::Linux, AquaArch::Amd64).unwrap().unwrap();
		assert_eq!(asset.url.as_str(), format!("https://{url}"), "{package}");
		assert_eq!(asset.name, name, "{package}");
	}
}

#[test]
fn locates_files() {
	let archive = r#"[{name: tool, src: "{{.AssetWithoutExt}}/bin/{{.FileName}}"}]"#;
	let link = "[{name: tool, src: bin/tool, link: t}]";
	let cases = [
		("", "r.zip", "[]", AquaOs::Linux, vec![("r", "r", None)]), // a package without files has one named after its repository
		("o/r/tool", "r.zip", "[]", AquaOs::Linux, vec![("tool", "tool", None)]), // the last segment of the package name takes precedence
		("", "r.zip", "[{name: a}, {name: b}]", AquaOs::Linux, vec![("a", "a", None), ("b", "b", None)]),
		("", "r_v1.zip", archive, AquaOs::Linux, vec![("tool", "r_v1/bin/tool", None)]),
		("", "r_v1.zip", archive, AquaOs::Windows, vec![("tool", "r_v1/bin/tool.exe", None)]),
		("", "r.zip", "[{name: tool, src: tool.cmd}]", AquaOs::Windows, vec![("tool", "tool.cmd", None)]), // an extension is kept
		// a link sits next to its file
		("", "r.zip", link, AquaOs::Linux, vec![("tool", "bin/tool", Some("bin/t"))]),
		("", "r.zip", link, AquaOs::Windows, vec![("tool", "bin/tool.exe", Some("bin/t.exe"))]),
		// a raw asset is the file itself
		("", "r_v1", archive, AquaOs::Linux, vec![("tool", "r_v1", None)]),
		("", "r_v1", archive, AquaOs::Windows, vec![("tool", "r_v1.exe", None)]),
	];
	for (name, asset_name, files, os, expected) in cases {
		let package = formatdoc! {"
		type: github_release
		name: {name:?}
		repo_owner: o
		repo_name: r
		asset: {asset_name}
		files: {files}
		"};
		let asset = asset(&package, "v1", os, AquaArch::Amd64).unwrap().unwrap();
		let files: Vec<_> = asset
			.files
			.iter()
			.map(|file| (file.name.as_str(), file.path.as_str(), file.link.as_deref()))
			.collect();
		assert_eq!(files, expected, "{os:?}\n{package}");
	}
}
