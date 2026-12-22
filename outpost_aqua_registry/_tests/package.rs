use std::collections::BTreeMap;

use indoc::{formatdoc, indoc};
use outpost_aqua_registry::{AquaArch, AquaAsset, AquaFormat, AquaOs, AquaPackageError, AquaPackageType, AquaPlatform, AquaRegistry, AquaVersionOrigin};

use crate::_fixtures::registry;

mod asset {
	use super::*;

	fn _asset(package: &str, version: &str, os: AquaOs, arch: AquaArch) -> Result<Option<AquaAsset>, AquaPackageError> {
		let platform = AquaPlatform { os, arch, variants: &[] };
		registry(package).package("alias").unwrap().asset(version, &platform, &BTreeMap::new())
	}

	#[test]
	fn locates_assets() {
		let cases = [
			// forges other than github escape the slashes of a tag
			("forgejo_release", "o", "asset: a", "h.io/o/r/releases/download/cli%2Fv1/a", "a"),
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
			let asset = _asset(&package, "cli/v1", AquaOs::Linux, AquaArch::Amd64).unwrap().unwrap();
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
			let asset = _asset(&package, "v1", os, AquaArch::Amd64).unwrap().unwrap();
			let files: Vec<_> = asset
				.files
				.iter()
				.map(|file| (file.name.as_str(), file.path.as_str(), file.link.as_deref()))
				.collect();
			assert_eq!(files, expected, "{os:?}\n{package}");
		}
	}

	#[test]
	fn detects_formats() {
		let cases = [
			("github_release", "r", "", AquaFormat::Raw),
			("github_release", "r.jar", "", AquaFormat::Raw),
			("github_release", "r.gz", "raw", AquaFormat::Raw), // the format of the package takes precedence over the asset name
			("github_release", "r.tar.gz", "", AquaFormat::TarGz),
			("github_release", "r.tgz", "", AquaFormat::TarGz),
			("github_archive", "r", "zip", AquaFormat::TarGz), // a github archive is always a tar.gz
			("github_release", "r.gz", "", AquaFormat::Gz),
			("github_release", "r.zip", "", AquaFormat::Zip),
		];
		for (package_type, asset_name, format, expected) in cases {
			let package = formatdoc! {"
			type: {package_type}
			repo_owner: o
			repo_name: r
			asset: {asset_name}
			format: {format:?}
			"};
			let asset = _asset(&package, "v1", AquaOs::Linux, AquaArch::Amd64).unwrap().unwrap();
			assert_eq!(asset.format, expected, "{package}");
		}
	}

	#[test]
	fn appends_extensions() {
		let cases = [
			("github_release", "r", "tar.gz", "", AquaOs::Linux, "r.tar.gz"),
			("github_release", "r.tgz", "tar.gz", "", AquaOs::Linux, "r.tgz"), // an archive extension is kept
			("github_release", "r", "tar.gz", "append_ext: false", AquaOs::Linux, "r"),
			("github_release", "r", "", "", AquaOs::Windows, "r.exe"),
			("github_release", "r-v1.2.3", "", "", AquaOs::Windows, "r-v1.2.3.exe"), // the .3 of the version is not an extension
			("github_release", "r.zip", "", "", AquaOs::Windows, "r.zip"),
			("github_release", "r", "raw", "windows_ext: .cmd", AquaOs::Windows, "r.cmd"),
			("github_release", "r", "raw", "complete_windows_ext: false", AquaOs::Windows, "r"),
			// a script gets an extension only when the package asks for one
			("github_content", "r", "raw", "", AquaOs::Windows, "r"),
			("github_content", "r", "raw", "complete_windows_ext: true", AquaOs::Windows, "r.sh"),
		];
		for (package_type, asset_name, format, field, os, expected) in cases {
			let package = formatdoc! {"
			type: {package_type}
			repo_owner: o
			repo_name: r
			asset: {asset_name}
			path: {asset_name}
			format: {format:?}
			{field}
			"};
			let asset = _asset(&package, "v1.2.3", os, AquaArch::Amd64).unwrap().unwrap();
			assert_eq!(asset.name, expected, "{os:?}\n{package}");
		}
	}

	#[test]
	fn applies_version_overrides() {
		let package = indoc! {r#"
		type: github_release
		repo_owner: o
		repo_name: r
		asset: a
		format: raw
		version_constraint: semver(">=3.0.0")
		version_overrides:
		  - type: http
		    url: https://h.io/{{.Version}}
		    version_constraint: semver("<1.0.0")
		  - asset: b
		    version_constraint: semver("<2.0.0")
		  - asset: c
		    version_constraint: semver("<2.5.0")
		  - asset: "{{.SemVer}}"
		    version_constraint: semver("<2.0.0")
		    version_prefix: cli-
		"#};
		let cases = [
			("v0.9.0", "h.io/v0.9.0"),
			("v1.0.0", "github.com/o/r/releases/download/v1.0.0/b"), // only the first matching override applies
			("v2.0.0", "github.com/o/r/releases/download/v2.0.0/c"),
			("v2.5.0", "github.com/o/r/releases/download/v2.5.0/a"), // the package is used as it is when nothing matches
			("v3.0.0", "github.com/o/r/releases/download/v3.0.0/a"),
			("cli-1.0.0", "github.com/o/r/releases/download/cli-1.0.0/1.0.0"),
		];
		for (version, url) in cases {
			let asset = _asset(package, version, AquaOs::Linux, AquaArch::Amd64).unwrap().unwrap();
			assert_eq!(asset.url.as_str(), format!("https://{url}"), "{version}");
		}
	}

	#[test]
	fn applies_platform_overrides() {
		let registry = AquaRegistry::parse(indoc! {r#"
		packages:
		  - type: github_release
		    repo_owner: o
		    repo_name: r
		    asset: "{{.OS}}_{{.Arch}}"
		    replacements:
		      386: i386
		      amd64: x86_64
		    format_overrides:
		      - goos: windows
		        format: zip
		    overrides:
		      - goos: linux
		        variants:
		          - key: libc
		            value: musl
		        asset: "{{.OS}}_{{.Arch}}_musl"
		      - goos: linux
		        replacements:
		          linux: Linux
		      - envs: [darwin/arm64]
		        asset: universal
		"#})
		.unwrap();
		let package = registry.package("o/r").unwrap();
		let cases = [
			(AquaOs::Linux, AquaArch::Amd64, "musl", "linux_x86_64_musl"), // only the first matching override applies
			(AquaOs::Linux, AquaArch::Amd64, "", "Linux_x86_64"),
			(AquaOs::Darwin, AquaArch::Amd64, "", "darwin_x86_64"),
			(AquaOs::Darwin, AquaArch::Arm64, "", "universal"),
			(AquaOs::Windows, AquaArch::Amd64, "", "windows_x86_64.zip"),
		];
		for (os, arch, libc, expected) in cases {
			let platform = AquaPlatform {
				os,
				arch,
				variants: &[("libc", libc)],
			};
			let asset = package.asset("v1", &platform, &BTreeMap::new()).unwrap().unwrap();
			assert_eq!(asset.name, expected, "{platform:?}");
		}
	}

	#[test]
	fn applies_supported_envs() {
		let cases = [
			("[all]", AquaOs::Linux, AquaArch::Amd64, true),
			("[linux]", AquaOs::Linux, AquaArch::Amd64, true),
			("[linux]", AquaOs::Darwin, AquaArch::Amd64, false),
			("[amd64]", AquaOs::Linux, AquaArch::Amd64, true),
			("[amd64]", AquaOs::Linux, AquaArch::Arm64, false),
			("[windows, linux/amd64]", AquaOs::Linux, AquaArch::Amd64, true),
			("[windows, linux/amd64]", AquaOs::Linux, AquaArch::Arm64, false),
		];
		for (envs, os, arch, expected) in cases {
			let package = formatdoc! {"
			type: github_release
			repo_owner: o
			repo_name: r
			asset: a
			supported_envs: {envs}
			"};
			let asset = _asset(&package, "v1", os, arch).unwrap();
			assert_eq!(asset.is_some(), expected, "{envs} {os:?} {arch:?}");
		}
	}

	#[test]
	fn applies_emulation() {
		let cases = [
			("", AquaOs::Darwin, None),
			("rosetta2: true", AquaOs::Darwin, Some("amd64")),
			("rosetta2: true", AquaOs::Linux, None),
			("rosetta2: true", AquaOs::Windows, None),
			("windows_arm_emulation: true", AquaOs::Darwin, None),
			("windows_arm_emulation: true", AquaOs::Linux, None),
			("windows_arm_emulation: true", AquaOs::Windows, Some("amd64.exe")),
		];
		for (field, os, expected) in cases {
			let package = formatdoc! {"
			type: github_release
			repo_owner: o
			repo_name: r
			asset: '{{{{.Arch}}}}'
			supported_envs: [amd64]
			{field}
			"};
			let asset = _asset(&package, "v1", os, AquaArch::Arm64).unwrap();
			assert_eq!(asset.map(|asset| asset.name).as_deref(), expected, "{field} {os:?}");
		}
	}

	#[test]
	fn applies_vars() {
		let platform = AquaPlatform {
			os: AquaOs::Linux,
			arch: AquaArch::Amd64,
			variants: &[],
		};
		let user_vars = BTreeMap::from([("a".to_owned(), "user".to_owned()), ("b".to_owned(), "user".to_owned())]);
		let cases = [
			("{{.Vars.a}}", BTreeMap::new(), "default"),
			("{{.Vars.a}}", user_vars.clone(), "user"),
			("{{.Vars.b}}", user_vars, "user"), // a var needs no declaration
		];
		for (template, vars, expected) in cases {
			let yaml = formatdoc! {"
			packages:
			  - type: github_release
			    repo_owner: o
			    repo_name: r
			    asset: {template:?}
			    vars:
			      - name: a
			        default: default
			"};
			let registry = AquaRegistry::parse(&yaml).unwrap();
			let asset = registry.package("o/r").unwrap().asset("v1", &platform, &vars).unwrap().unwrap();
			assert_eq!(asset.name, expected, "{template} {vars:?}");
		}
	}

	#[test]
	fn rejects_invalid_assets() {
		let error_message = indoc! {r#"
		version_constraint: "false"
		version_overrides:
		  - version_constraint: "true"
		    error_message: use v2
		"#};
		let required_var = "vars: [{name: a, required: true}]";
		let link = "files: [{name: a, link: ../b}]";
		let cases = [
			("gitea_release", "r", "", "the package has no host"),
			("github_release", "", "", "the package has no asset"),
			("cargo", "", "", "the package type cargo is not supported"),
			("github_release", "r", "no_asset: true", "the package has no asset for this version"),
			("github_release", "r", error_message, "the package cannot be installed at this version:\nuse v2"),
			("github_release", "r", required_var, "the package needs a value for the var a"),
			("github_release", "r.deb", "", "the format of the asset 'r.deb' is unknown"),
			("github_release", "r.dmg", "", "the format dmg is not supported"),
			("github_release", "{{.OS", "", "invalid aqua template '{{.OS':\nunclosed action"),
			("http", "", "url: r", "the url 'r' is not valid"),
			// a file or link cannot leave its directory
			("github_release", "r", "files: [{name: ../a}]", "the file name '../a' is not a single file name"),
			("github_release", "r", link, "the file name '../b' is not a single file name"),
		];
		for (package_type, asset_name, field, expected) in cases {
			let package = formatdoc! {"
			type: {package_type}
			repo_owner: o
			repo_name: r
			asset: {asset_name:?}
			{field}
			"};
			let error = _asset(&package, "v1", AquaOs::Linux, AquaArch::Amd64).unwrap_err();
			assert_eq!(error.to_string(), expected, "{package}");
		}
	}
}

mod version {
	use super::*;

	#[test]
	fn accepts_versions() {
		let prefixed = indoc! {r#"
		version_constraint: semver(">=2.0.0")
		version_prefix: cli-
		"#};
		let cases = [
			("", "v1.0.0", true),
			(r#"version_constraint: semver(">=2.0.0")"#, "v1.0.0", false),
			(r#"version_constraint: semver(">=2.0.0")"#, "v2.0.0", true),
			(r#"version_constraint: semver("2.0.0")"#, "v2.0.0", false), // a constraint that fails to evaluate matches nothing
			(r#"version_filter: Version not contains "-""#, "v1.0.0", true),
			(r#"version_filter: Version not contains "-""#, "v1.0.0-rc1", false),
			(r#"version_filter: Version"#, "v1.0.0", false), // a filter that fails to evaluate matches nothing
			(prefixed, "v2.0.0", false),
			(prefixed, "cli-1.0.0", false),
			(prefixed, "cli-2.0.0", true),
			("no_asset: true", "v1.0.0", false),
		];
		for (field, version, expected) in cases {
			let package = formatdoc! {"
			type: github_release
			name: tool
			{field}
			"};
			let accepted = registry(&package).package("alias").unwrap().accepts_version(version).unwrap();
			assert_eq!(accepted, expected, "{version}\n{package}");
		}
	}

	#[test]
	fn accepts_versions_by_override() {
		let registry = registry(indoc! {r#"
		type: github_release
		name: tool
		version_constraint: semver(">=3.0.0")
		version_overrides:
		  - version_constraint: semver("<1.0.0")
		    no_asset: true
		  - version_constraint: semver("<2.0.0")
		    error_message: use v2
		  - version_constraint: semver("<2.5.0")
		  - version_constraint: semver("<2.0.0")
		    version_filter: Version contains "rc"
		    version_prefix: cli-
		version_filter: Version not contains "-"
		"#});
		let package = registry.package("alias").unwrap();
		let cases = [
			// only the first matching override decides
			("v0.9.0", false),
			("v1.0.0", false),
			("v2.0.0", true),
			("v2.0.0-rc1", false), // an override without a filter uses the one of the package
			("v2.5.0", false),     // nothing matches
			("v3.0.0", true),
			// the filter and prefix of an override take precedence
			("cli-1.0.0", false),
			("cli-1.0.0-rc1", true),
		];
		for (version, expected) in cases {
			assert_eq!(package.accepts_version(version).unwrap(), expected, "{version}");
		}
	}

	#[test]
	fn locates_origins() {
		let forge = |r#type, host| AquaVersionOrigin::ForgeRelease {
			r#type,
			host,
			owner: "o",
			repo: "r",
		};
		let release = AquaVersionOrigin::GithubRelease { owner: "o", repo: "r" };
		let tag = AquaVersionOrigin::GithubTag { owner: "o", repo: "r" };
		let cases = [
			("forgejo_release", "h.io", "", forge(AquaPackageType::ForgejoRelease, "h.io")),
			("gitea_release", "h.io", "", forge(AquaPackageType::GiteaRelease, "h.io")),
			("gitlab_release", "", "", forge(AquaPackageType::GitlabRelease, "gitlab.com")),
			("gitlab_release", "h.io", "", forge(AquaPackageType::GitlabRelease, "h.io")),
			("github_archive", "", "", release),
			("github_content", "", "", release),
			("github_release", "", "", release),
			("github_release", "", "github_tag", tag),
			("http", "", "", release),
		];
		for (package_type, host, version_source, expected) in cases {
			let package = formatdoc! {"
			type: {package_type}
			host: {host:?}
			repo_owner: o
			repo_name: r
			version_source: {version_source:?}
			"};
			let registry = registry(&package);
			let origin = registry.package("alias").unwrap().version_origin(None).unwrap();
			assert_eq!(origin, Some(expected), "{package}");
		}
		// a package without a repository has no origin
		let registry = registry("type: http\nname: tool");
		assert_eq!(registry.package("alias").unwrap().version_origin(None).unwrap(), None);
	}

	#[test]
	fn locates_origins_by_override() {
		let registry = registry(indoc! {r#"
		type: github_release
		repo_owner: o
		repo_name: r
		version_constraint: semver(">=3.0.0")
		version_overrides:
		  - type: gitlab_release
		    version_constraint: semver("<1.0.0")
		  - repo_owner: a
		    repo_name: b
		    version_constraint: semver("<2.0.0")
		  - version_constraint: semver("<3.0.0")
		    version_source: github_tag
		"#});
		let package = registry.package("alias").unwrap();
		let github = AquaVersionOrigin::GithubRelease { owner: "o", repo: "r" };
		let gitlab = AquaVersionOrigin::ForgeRelease {
			r#type: AquaPackageType::GitlabRelease,
			host: "gitlab.com",
			owner: "o",
			repo: "r",
		};
		let cases = [
			(None, github), // without a current version no override applies
			(Some("v0.9.0"), gitlab),
			(Some("v1.0.0"), AquaVersionOrigin::GithubRelease { owner: "a", repo: "b" }),
			(Some("v2.0.0"), AquaVersionOrigin::GithubTag { owner: "o", repo: "r" }),
			(Some("v3.0.0"), github),
		];
		for (version, expected) in cases {
			assert_eq!(package.version_origin(version).unwrap(), Some(expected), "{version:?}");
		}
	}

	#[test]
	fn rejects_invalid_filters() {
		let package_filter = "version_filter: Foo";
		let override_filter = indoc! {r#"
		version_constraint: "false"
		version_overrides:
		  - version_filter: Foo
		"#};
		for field in [package_filter, override_filter] {
			let package = formatdoc! {"
			type: github_release
			name: tool
			{field}
			"};
			let error = registry(&package).package("alias").unwrap().accepts_version("v1").unwrap_err();
			assert_eq!(error.to_string(), "invalid aqua expression 'Foo':\nunknown name 'Foo'", "{package}");
		}
	}

	#[test]
	fn rejects_invalid_origins() {
		#[rustfmt::skip]
		let cases = [
			("gitea_release", "o", "r", "", "the package has no host"),
			("gitea_release", "", "r", "host: h.io", "the package has no repo_owner"),
			("gitea_release", "o", "", "host: h.io", "the package has no repo_name"),
			("cargo", "o", "r", "", "the package type cargo is not supported"),
			("go_build", "o", "r", "", "the package type go_build is not supported"),
			("go_install", "o", "r", "", "the package type go_install is not supported"),
			("new", "o", "r", "", "the package type unknown is not supported"), // a newer registry can add types
			("http", "o", "r", "go_version_path: p", "listing versions from the go module proxy is not supported"),
		];
		for (package_type, repo_owner, repo_name, field, expected) in cases {
			let package = formatdoc! {"
			type: {package_type}
			name: tool
			repo_owner: {repo_owner:?}
			repo_name: {repo_name:?}
			{field}
			"};
			let registry = registry(&package);
			let error = registry.package("alias").unwrap().version_origin(None).unwrap_err();
			assert_eq!(error.to_string(), expected, "{package}");
		}
	}
}
