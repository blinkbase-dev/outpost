use indoc::{formatdoc, indoc};
use outpost_aqua_registry::{AquaPackageType, AquaRegistry};

#[test]
fn finds_packages_by_name() {
	let registry = AquaRegistry::parse(indoc! {r#"
	packages:
	  - type: github_release
	    name: named
	    repo_owner: a
	    repo_name: r
	  - type: github_release
	    repo_owner: b
	    repo_name: r
	  - type: github_release
	    name: ""
	    repo_owner: c
	    repo_name: r
	  - type: github_release
	    repo_owner: d
	  - type: http
	    url: https://example.com/x
	  - type: github_release
	    repo_owner: e
	    repo_name: r
	"#})
	.unwrap();
	let cases = [
		("named", Some("a")),
		("a/r", None), // a name takes precedence over the repository
		("b/r", Some("b")),
		("c/r", Some("c")), // an empty name counts as unset
		("d", None),        // an owner without a repository gives no name
		("e/r", Some("e")),
		("unknown", None),
	];
	for (name, expected) in cases {
		let owner = registry.package(name).and_then(|package| package.repo_owner.as_deref());
		assert_eq!(owner, expected, "{name}");
	}
}

#[test]
fn finds_packages_by_alias() {
	let registry = AquaRegistry::parse(indoc! {r#"
	packages:
	  - type: github_release
	    aliases:
	      - name: first
	      - name: ""
	      - name: second
	    repo_owner: a
	    repo_name: r
	"#})
	.unwrap();
	let cases = [
		("a/r", Some("a")),
		("first", Some("a")),
		("second", Some("a")),
		("", None), // an empty alias is skipped
	];
	for (name, expected) in cases {
		let owner = registry.package(name).and_then(|package| package.repo_owner.as_deref());
		assert_eq!(owner, expected, "{name}");
	}
}

#[test]
fn finds_packages_by_first_claim() {
	let registry = AquaRegistry::parse(indoc! {r#"
	packages:
	  - type: github_release
	    name: first
	    aliases:
	      - name: shared
	    repo_owner: a
	    repo_name: r
	  - type: github_release
	    name: first
	    aliases:
	      - name: b-alias
	    repo_owner: b
	    repo_name: r
	  - type: github_release
	    name: c
	    aliases:
	      - name: first
	      - name: shared
	      - name: c-alias
	    repo_owner: c
	    repo_name: r
	  - type: github_release
	    name: shared
	    aliases:
	      - name: d-alias
	    repo_owner: d
	    repo_name: r
	"#})
	.unwrap();
	let cases = [
		("first", Some("a")),
		("b-alias", None), // a package with a taken name is skipped with its aliases
		("c", Some("c")),
		("c-alias", Some("c")), // only the taken aliases of a package are skipped
		("shared", Some("a")),
		("d-alias", None), // a name can also be taken by an alias
	];
	for (name, expected) in cases {
		let owner = registry.package(name).and_then(|package| package.repo_owner.as_deref());
		assert_eq!(owner, expected, "{name}");
	}
}

#[test]
fn prefixes_names_with_forge_hosts() {
	let cases = [
		("forgejo_release", Some("codeberg.org"), "codeberg.org/o/r"),
		("gitea_release", Some("gitea.com"), "gitea.com/o/r"),
		("gitea_release", None, "o/r"),
		("gitlab_release", Some("gitlab.example.com"), "gitlab.example.com/o/r"),
		("gitlab_release", None, "gitlab.com/o/r"),
		("gitlab_release", Some(""), "gitlab.com/o/r"), // an empty host counts as unset
		("github_release", Some("github.com"), "o/r"),
	];
	for (package_type, host, expected) in cases {
		let host = host.map(|host| format!("host: {host:?}")).unwrap_or_default();
		let yaml = formatdoc! {"
		packages:
		  - type: {package_type}
		    repo_owner: o
		    repo_name: r
		    {host}
		"};
		let registry = AquaRegistry::parse(&yaml).unwrap();
		assert!(registry.package(expected).is_some(), "{yaml}");
	}
}

#[test]
fn ignores_unknown_fields() {
	let registry = AquaRegistry::parse(indoc! {r#"
	packages:
	  - type: github_release
	    aliases:
	      - name: alias
	        unknown: x
	    repo_owner: o
	    repo_name: r
	    files:
	      - name: r
	        dir: x
	        unknown: x
	    overrides:
	      - goos: linux
	        minisign: [x]
	        unknown: x
	    version_overrides:
	      - version_constraint: "true"
	        build:
	          enabled: false
	        unknown: x
	    version_source: x
	    checksum:
	      type: x
	      asset: x
	      file_format: x
	      algorithm: x
	      unknown: x
	    description: x
	    search_words: [a, b]
	    cosign:
	      enabled: true
	      opts: [--key, x]
	    slsa_provenance: x
	    unknown: x
	  - type: x
	    repo_owner: x
	    repo_name: r
	unknown: x
	"#})
	.unwrap();
	assert!(registry.package("o/r").is_some());
	assert!(registry.package("alias").is_some());
	assert!(matches!(registry.package("x/r").unwrap().r#type, AquaPackageType::Unknown));
}

#[test]
fn rejects_at_parse() {
	let alias_without_name = indoc! {"
	packages:
	  - type: github_release
	    aliases:
	      - {}
	"};
	let cases = [
		("{}", "missing field `packages`"),
		("packages: [", "unclosed bracket '['"),
		("packages: x", "expected sequence start"),
		(alias_without_name, "missing field `name`"),
	];
	for (yaml, expected) in cases {
		let message = AquaRegistry::parse(yaml).unwrap_err().to_string();
		assert!(message.starts_with("aqua registry parse failed:\n") && message.contains(expected), "{message}");
	}
}
