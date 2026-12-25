use std::collections::BTreeMap;

use indoc::{formatdoc, indoc};
use outpost_aqua_registry::{
	AquaArch,
	AquaAsset,
	AquaAssetChecksum,
	AquaFormat,
	AquaOs,
	AquaPackageError,
	AquaPackageType,
	AquaPackageView,
	AquaPlatform,
	AquaRegistry,
	AquaVersionProvider,
};

use crate::_fixtures::registry;

mod asset {
	use super::*;

	fn _asset(package: &str, version: &str, os: AquaOs, arch: AquaArch) -> Result<Option<AquaAsset>, AquaPackageError> {
		let platform = AquaPlatform { os, arch, variants: &[] };
		AquaPackageView::new(registry(package).package("alias").unwrap())
			.with_version(version)
			.with_platform(&platform)
			.asset(&BTreeMap::new())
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
			assert_eq!(asset.r#type.to_string(), package_type, "{package}");
			assert_eq!(asset.repo_owner.as_deref(), Some(repo_owner), "{package}");
			assert_eq!(asset.repo_name.as_deref(), Some("r"), "{package}");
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
		let view = AquaPackageView::new(registry.package("o/r").unwrap());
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
			let view = view.clone().with_version("v1").with_platform(&platform);
			let asset = view.asset(&BTreeMap::new()).unwrap().unwrap();
			assert_eq!(asset.name, expected, "{platform:?}");
		}
	}

	#[test]
	fn applies_type_overrides() {
		// the first type drops the field that the second type needs
		let cases = [
			("gitlab_release", "http", "url"),
			("github_archive", "github_release", "asset"),
			("github_content", "github_release", "asset"),
			("github_release", "http", "url"),
			("http", "github_content", "path"),
		];
		for (version_type, platform_type, field) in cases {
			let package = formatdoc! {r#"
			type: github_release
			repo_owner: o
			repo_name: r
			asset: a
			url: https://h.io/a
			path: a
			overrides:
			  - type: {platform_type}
			version_constraint: "false"
			version_overrides:
			  - type: {version_type}
			    version_constraint: "true"
			"#};
			let error = _asset(&package, "v1", AquaOs::Linux, AquaArch::Amd64).unwrap_err();
			assert_eq!(error.to_string(), format!("the package has no {field}"), "{package}");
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
			let view = AquaPackageView::new(registry.package("o/r").unwrap()).with_version("v1");
			let asset = view.with_platform(&platform).asset(&vars).unwrap().unwrap();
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
			let accepted = AquaPackageView::new(registry(&package).package("alias").unwrap())
				.accepts_version(version)
				.unwrap();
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
		let view = AquaPackageView::new(registry.package("alias").unwrap());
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
			assert_eq!(view.accepts_version(version).unwrap(), expected, "{version}");
		}
	}

	#[test]
	fn accepts_versions_restored_by_override() {
		let (os, arch) = (AquaOs::Linux, AquaArch::Amd64);
		let platform = AquaPlatform { os, arch, variants: &[] };
		for (field, expected) in [("", false), ("no_asset: false", true)] {
			let registry = registry(&formatdoc! {r#"
			type: github_release
			repo_owner: o
			repo_name: r
			asset: a
			version_constraint: "false"
			version_overrides:
			  - version_constraint: "true"
			    {field}
			no_asset: true
			"#});
			let view = AquaPackageView::new(registry.package("alias").unwrap());
			assert_eq!(view.accepts_version("v1").unwrap(), expected, "{field}");
			let asset = view.with_version("v1").with_platform(&platform).asset(&BTreeMap::new());
			assert_eq!(asset.is_ok(), expected, "{field}");
		}
	}

	#[test]
	fn finds_version_providers() {
		let forge = |r#type, host| AquaVersionProvider::ForgeReleases {
			r#type,
			host,
			owner: "o",
			repo: "r",
		};
		let release = AquaVersionProvider::GithubReleases { owner: "o", repo: "r" };
		let tag = AquaVersionProvider::GithubTags { owner: "o", repo: "r" };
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
			let provider = AquaPackageView::new(registry.package("alias").unwrap()).version_provider().unwrap();
			assert_eq!(provider, Some(expected), "{package}");
		}
		// a package without a repository has no origin
		let registry = registry("type: http\nname: tool");
		assert_eq!(AquaPackageView::new(registry.package("alias").unwrap()).version_provider().unwrap(), None);
	}

	#[test]
	fn finds_version_providers_by_override() {
		let registry = registry(indoc! {r#"
		type: github_release
		host: h.io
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
		let view = AquaPackageView::new(registry.package("alias").unwrap());
		let github = AquaVersionProvider::GithubReleases { owner: "o", repo: "r" };
		let gitlab = AquaVersionProvider::ForgeReleases {
			r#type: AquaPackageType::GitlabRelease,
			host: "gitlab.com",
			owner: "o",
			repo: "r",
		};
		let cases = [
			("v0.9.0", gitlab), // switching type drops the host of the package
			("v1.0.0", AquaVersionProvider::GithubReleases { owner: "a", repo: "b" }),
			("v2.0.0", AquaVersionProvider::GithubTags { owner: "o", repo: "r" }),
			("v3.0.0", github),
		];
		// without a version no override applies
		assert_eq!(view.version_provider().unwrap(), Some(github));
		for (version, expected) in cases {
			assert_eq!(view.clone().with_version(version).version_provider().unwrap(), Some(expected), "{version}");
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
			let error = AquaPackageView::new(registry(&package).package("alias").unwrap())
				.accepts_version("v1")
				.unwrap_err();
			assert_eq!(error.to_string(), "invalid aqua expression 'Foo':\nunknown name 'Foo'", "{package}");
		}
	}

	#[test]
	fn rejects_invalid_version_providers() {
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
			let error = AquaPackageView::new(registry.package("alias").unwrap()).version_provider().unwrap_err();
			assert_eq!(error.to_string(), expected, "{package}");
		}
	}
}

mod checksum {
	use super::*;

	fn _checksum(package: &str) -> Result<Option<AquaAssetChecksum>, AquaPackageError> {
		let (os, arch) = (AquaOs::Linux, AquaArch::Amd64);
		let platform = AquaPlatform { os, arch, variants: &[] };
		let asset = AquaPackageView::new(registry(package).package("alias").unwrap())
			.with_version("v1")
			.with_platform(&platform)
			.asset(&BTreeMap::new())?;
		Ok(asset.unwrap().checksum)
	}

	#[test]
	fn locates_checksums() {
		#[rustfmt::skip]
		let cases = [
			("github_release", "forgejo_release", "asset: sums", "h.io/o/r/releases/download/v1/sums"),
			("github_release", "gitea_release", "asset: sums", "h.io/o/r/releases/download/v1/sums"),
			("github_release", "gitlab_release", "asset: sums", "h.io/o/r/-/releases/v1/downloads/sums"),
			("github_release", "github_release", "asset: sums", "github.com/o/r/releases/download/v1/sums"),
			("github_release", "github_release", r#"asset: "{{.Asset}}.sha256""#, "github.com/o/r/releases/download/v1/r.zip.sha256"),
			("github_release", "http", "url: https://h.io/{{.Version}}", "h.io/v1"),
			// an http package can have its checksums on a release
			("http", "github_release", "asset: sums", "github.com/o/r/releases/download/v1/sums"),
			("http", "http", r#"url: "{{.AssetURL}}.sha256""#, "h.io/r.zip.sha256"),
		];
		for (package_type, checksum_type, field, url) in cases {
			let package = formatdoc! {"
			type: {package_type}
			host: h.io
			repo_owner: o
			repo_name: r
			asset: r.zip
			url: https://h.io/r.zip
			checksum:
			  type: {checksum_type}
			  {field}
			  algorithm: sha256
			"};
			let checksum = _checksum(&package).unwrap().unwrap();
			assert_eq!(checksum.url.as_str(), format!("https://{url}"), "{package}");
		}
		for field in ["", "checksum: {enabled: false}"] {
			let package = formatdoc! {"
			type: github_release
			repo_owner: o
			repo_name: r
			asset: r.zip
			{field}
			"};
			assert!(_checksum(&package).unwrap().is_none(), "{package}");
		}
	}

	#[test]
	fn applies_checksum_replacements() {
		let cases = [
			("", "Linux_x86_64"),
			("replacements: {linux: lin}", "lin_x86_64"), // the other replacements of the package still apply
			("replacements: {}", "linux_amd64"),          // an empty map clears the ones of the package
		];
		for (field, name) in cases {
			let package = formatdoc! {"
			type: github_release
			repo_owner: o
			repo_name: r
			asset: r.zip
			replacements:
			  amd64: x86_64
			  linux: Linux
			checksum:
			  type: github_release
			  asset: '{{{{.OS}}}}_{{{{.Arch}}}}'
			  algorithm: sha256
			  {field}
			"};
			let checksum = _checksum(&package).unwrap().unwrap();
			let url = format!("https://github.com/o/r/releases/download/v1/{name}");
			assert_eq!(checksum.url.as_str(), url, "{package}");
		}
	}

	#[test]
	fn finds_checksums() {
		let (a, b) = ("a".repeat(32), "b".repeat(32));
		#[rustfmt::skip]
		let cases = [
			("", "", format!("{a}\n"), "r.zip"),
			("", "", format!("{b}  r.tar.gz\n{a}  r.zip\n"), "r.zip"),
			("", "", format!("{b}\tr.tar.gz\n{a}\tr.zip\n"), "r.zip"),
			("", "", format!("{b} *r.tar.gz\n{a} *r.zip\n"), "r.zip"), // a star marks a file read in binary mode
			("", "", format!("{b}  dist/r.tar.gz\n{a}  dist/r.zip\n"), "r.zip"),
			("", "", format!("{b}  dist/r.zip\n{a}  r.zip\n"), "r.zip"), // the exact name takes precedence over a path
			("", "", format!("{b}  r.tar.gz\n{a}  r.zip\n"), "bin/r.zip"), // an asset in a directory is listed by its file name
			("raw", "", format!("{a}\n"), "r.zip"),
			("regexp", r"{checksum: ^MD5 = (.*)$}", format!("MD5 = \nMD5 = {a}\nMD5 = {b}\n"), "r.zip"), // the first match that is not empty
			("regexp", r"{checksum: (\w+)$, file: \((.+)\)}", format!("MD5 (r.tar.gz) = {b}\nMD5 (r.zip) = {a}\n"), "r.zip"),
		];
		for (file_format, pattern, content, asset) in cases {
			let package = formatdoc! {"
			type: github_release
			repo_owner: o
			repo_name: r
			asset: r.zip
			checksum:
			  type: github_release
			  asset: sums
			  file_format: {file_format}
			  algorithm: md5
			  pattern: {pattern}
			"};
			let checksum = _checksum(&package).unwrap().unwrap();
			assert_eq!(checksum.find(&content, asset).unwrap(), a, "{asset}\n{content}\n{package}");
		}
	}

	#[test]
	fn finds_checksums_by_algorithm() {
		for (algorithm, length) in [("md5", 32), ("sha1", 40), ("sha256", 64), ("sha512", 128)] {
			let package = formatdoc! {"
			type: github_release
			repo_owner: o
			repo_name: r
			asset: r.zip
			checksum:
			  type: github_release
			  asset: sums
			  algorithm: {algorithm}
			"};
			let checksum = _checksum(&package).unwrap().unwrap();
			// an uppercase checksum is returned in lowercase
			assert_eq!(checksum.find(&"A".repeat(length), "r.zip").unwrap(), "a".repeat(length), "{algorithm}");
		}
	}

	#[test]
	fn rejects_invalid_checksums() {
		#[rustfmt::skip]
		let cases = [
			("{asset: sums, algorithm: md5}", "the package has no checksum type"),
			("{type: new, asset: sums, algorithm: md5}", "the checksum type is not supported"), // a newer registry can add values
			("{type: github_release, algorithm: md5}", "the package has no checksum asset"),
			("{type: http, algorithm: md5}", "the package has no checksum url"),
			("{type: http, url: r, algorithm: md5}", "the url 'r' is not valid"),
			("{type: github_release, asset: sums, file_format: new, algorithm: md5}", "the checksum file format is unknown"),
			("{type: github_release, asset: sums}", "the package has no checksum algorithm"),
			("{type: github_release, asset: sums, algorithm: new}", "the checksum algorithm is not supported"),
			("{type: github_release, asset: sums, file_format: regexp, algorithm: md5}", "the checksum has no pattern"),
		];
		for (checksum, expected) in cases {
			let package = formatdoc! {"
			type: github_release
			repo_owner: o
			repo_name: r
			asset: r.zip
			checksum: {checksum}
			"};
			assert_eq!(_checksum(&package).unwrap_err().to_string(), expected, "{package}");
		}
	}

	#[test]
	fn rejects_invalid_checksum_files() {
		let (a, z) = ("a".repeat(32), "z".repeat(32));
		let not_found = "the checksum file has no checksum for the asset 'r.zip'";
		let not_hex = format!("the checksum '{z}' is not a hex digest of the algorithm's length");
		let invalid_pattern = "the checksum pattern is not valid:\n";
		#[rustfmt::skip]
		let cases = [
			("", "", String::new(), not_found),
			("", "", format!("{a}  r.tar.gz\n"), not_found),
			("", "", format!("{a}  x/r.zip\n{a}  y/r.zip\n"), not_found), // a path only matches when no other path ends in the same file name
			("", "", "aa".to_owned(), "the checksum 'aa' is not a hex digest of the algorithm's length"),
			("", "", z, &not_hex),
			("regexp", "{checksum: ^MD5 = (.*)$}", a.clone(), not_found),
			("regexp", "{checksum: (}", a.clone(), invalid_pattern),
			("regexp", "{checksum: (.*), file: (}", a, invalid_pattern),
		];
		for (file_format, pattern, content, expected) in cases {
			let package = formatdoc! {"
			type: github_release
			repo_owner: o
			repo_name: r
			asset: r.zip
			checksum:
			  type: github_release
			  asset: sums
			  file_format: {file_format}
			  algorithm: md5
			  pattern: {pattern}
			"};
			let checksum = _checksum(&package).unwrap().unwrap();
			let message = checksum.find(&content, "r.zip").unwrap_err().to_string();
			// the pattern error appends the regex crate's own multi line message
			assert!(message.starts_with(expected), "{message}\n{content}\n{package}");
		}
	}
}
