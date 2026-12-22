use std::collections::BTreeMap;

use outpost_aqua_registry::{AquaTemplate, AquaTemplateError, AquaTemplateInput};

fn _render(template: &str) -> Result<String, AquaTemplateError> {
	let vars = BTreeMap::from([("flavor".to_owned(), "musl".to_owned())]);
	let input = AquaTemplateInput {
		version: Some("v1.2.3"),
		semver: Some("1.2.3"),
		goos: Some("linux"),
		goarch: Some("amd64"),
		os: Some("Linux"),
		arch: Some("x86_64"),
		format: Some("tar.gz"),
		file_name: Some("gh"),
		asset: Some("gh_1.2.3_linux.tar.gz"),
		asset_without_ext: Some("gh_1.2.3_linux"),
		asset_url: Some("https://example.com/gh_1.2.3_linux.tar.gz"),
		vars: Some(&vars),
	};
	AquaTemplate::parse(template)?.render(&input)
}

#[test]
fn renders_fields() {
	let cases = [
		(r#""#, ""),
		(r#"plain"#, "plain"),
		(r#"{{.Version}}"#, "v1.2.3"),
		(r#"{{.SemVer}}"#, "1.2.3"),
		(r#"{{.GOOS}}"#, "linux"),
		(r#"{{.GOARCH}}"#, "amd64"),
		(r#"{{.OS}}"#, "Linux"),
		(r#"{{.Arch}}"#, "x86_64"),
		(r#"{{.Format}}"#, "tar.gz"),
		(r#"{{.FileName}}"#, "gh"),
		(r#"{{.Asset}}"#, "gh_1.2.3_linux.tar.gz"),
		(r#"{{.AssetWithoutExt}}"#, "gh_1.2.3_linux"),
		(r#"{{.AssetURL}}"#, "https://example.com/gh_1.2.3_linux.tar.gz"),
		(r#"{{.Vars.flavor}}"#, "musl"),
		(r#"{{.Vars}}"#, "map[flavor:musl]"),
		(r#"{{.Foo}}"#, "<no value>"),
		(r#"{{.Vars.none}}"#, "<no value>"),
		(r#"{{.Vars.none.deeper}}"#, "<no value>"),
	];
	for (template, expected) in cases {
		assert_eq!(_render(template).unwrap_or_else(|error| panic!("{error}")), expected, "{template}");
	}
	// an input left unset prints the same placeholder as an unknown name
	for template in [r#"{{.Version}}"#, r#"{{.Vars.flavor}}"#] {
		let rendered = AquaTemplate::parse(template).unwrap().render(&AquaTemplateInput::default()).unwrap();
		assert_eq!(rendered, "<no value>", "{template}");
	}
}

#[test]
fn renders_functions() {
	let cases = [
		(r#"{{and .GOOS .GOARCH}}"#, "amd64"),
		(r#"{{and "" (semver "bad")}}"#, ""),
		(r#"{{eq .GOOS "darwin" "linux"}}"#, "true"),
		(r#"{{eq .GOOS "darwin"}}"#, "false"),
		(r#"{{eq (semver .Version).Major 1}}"#, "true"),
		(r#"{{eq .Vars.none .Vars.other}}"#, "true"),
		(r#"{{eq .Vars.none ""}}"#, "false"),
		(r#"{{index (splitList "." .Version) 2}}"#, "3"),
		(r#"{{index .Vars "flavor"}}"#, "musl"),
		(r#"{{index .Vars "none"}}"#, "<no value>"),
		(r#"{{ne .GOOS "windows"}}"#, "true"),
		(r#"{{not .Vars.none}}"#, "true"),
		(r#"{{or "" .GOOS}}"#, "linux"),
		(r#"{{or .GOOS (semver "bad")}}"#, "linux"),
		(r#"{{regexFind "[0-9]+" .Version}}"#, "1"),
		(r#"{{regexFind "x+" .Version}}"#, ""),
		(r#"{{replace "." "_" .Version}}"#, "v1_2_3"),
		(r#"{{semver .Version}}"#, "1.2.3"),
		(r#"{{semver "v1"}}"#, "1.0.0"),
		(r#"{{semver "01.2.3"}}"#, "1.2.3"),
		(r#"{{semver "1.2.3-rc.1+b"}}"#, "1.2.3-rc.1+b"),
		(r#"{{(semver "1.2.3").Patch}}"#, "3"),
		(r#"{{splitList "." .Version}}"#, "[v1 2 3]"),
		(r#"{{splitList "" "ab"}}"#, "[a b]"),
		(r#"{{title .GOOS}}"#, "Linux"),
		(r#"{{title "foo-bar baz_qux"}}"#, "Foo-Bar Baz_qux"),
		(r#"{{title "éfoo ßbar"}}"#, "Éfoo ßbar"),
		(r#"{{trimPrefix "v" .Version}}"#, "1.2.3"),
		(r#"{{trimPrefix "x" .Version}}"#, "v1.2.3"),
		(r#"{{trimSuffix ".3" .Version}}"#, "v1.2"),
		(r#"{{trimV .Version}}"#, "1.2.3"),
		(r#"{{trimV "1.2.3"}}"#, "1.2.3"),
	];
	for (template, expected) in cases {
		assert_eq!(_render(template).unwrap_or_else(|error| panic!("{error}")), expected, "{template}");
	}
}

#[test]
fn renders_pipelines() {
	let cases = [
		(r#"{{.Version | trimV}}"#, "1.2.3"),
		(r#"{{.Version | trimPrefix "v" | replace "." "-"}}"#, "1-2-3"),
		(r#"{{"x-1" | trimPrefix "x-"}}"#, "1"),
		(r#"{{index (splitList "." (trimV .Version)) 1}}"#, "2"),
		(r#"{{(semver .Version).Major}}.{{(semver .Version).Minor}}"#, "1.2"),
	];
	for (template, expected) in cases {
		assert_eq!(_render(template).unwrap_or_else(|error| panic!("{error}")), expected, "{template}");
	}
}

#[test]
fn renders_conditionals() {
	let cases = [
		(r#"{{if eq .GOOS "linux"}}y{{end}}"#, "y"),
		(r#"{{if eq .GOOS "windows"}}y{{end}}"#, ""),
		(r#"{{if eq .GOOS "windows"}}zip{{else if eq .GOOS "darwin"}}pkg{{else}}tgz{{end}}"#, "tgz"),
		(r#"{{if .GOOS}}{{if .Vars.none}}a{{else}}b{{end}}{{end}}"#, "b"),
		(r#"{{if .Vars.none}}y{{else}}n{{end}}"#, "n"),
		(r#"{{if ""}}y{{else}}n{{end}}"#, "n"),
		(r#"{{if 0}}y{{else}}n{{end}}"#, "n"),
		(r#"{{if false}}y{{else}}n{{end}}"#, "n"),
		(r#"{{if .Vars}}y{{else}}n{{end}}"#, "y"),
		(r#"{{if (splitList "," "")}}y{{else}}n{{end}}"#, "y"),
	];
	for (template, expected) in cases {
		assert_eq!(_render(template).unwrap_or_else(|error| panic!("{error}")), expected, "{template}");
	}
}

#[test]
fn renders_literals() {
	let cases = [
		(r#"{{"a"}}"#, "a"),
		(r#"{{"a\"b\\c\n\t"}}"#, "a\"b\\c\n\t"),
		("{{`a\r\nb`}}", "a\nb"),
		(r#"{{-3}}"#, "-3"),
		(r#"{{0}}"#, "0"),
		(r#"{{true}}"#, "true"),
		(r#"{{false}}"#, "false"),
	];
	for (template, expected) in cases {
		assert_eq!(_render(template).unwrap_or_else(|error| panic!("{error}")), expected, "{template}");
	}
}

#[test]
fn trims_whitespace_at_markers() {
	let cases = [
		(r#"a {{- .GOOS -}} b"#, "alinuxb"),
		("a \n\t{{- .GOOS}}", "alinux"),
		("{{.GOOS -}} \n b", "linuxb"),
		(r#"{{- .GOOS}}"#, "linux"),
		(r#"a {{-3}}"#, "a -3"), // a marker needs a space, so this is a negative number
	];
	for (template, expected) in cases {
		assert_eq!(_render(template).unwrap_or_else(|error| panic!("{error}")), expected, "{template}");
	}
}

#[test]
fn rejects_at_parse() {
	#[rustfmt::skip]
	let cases = [
		(r#"{{.}}"#, "'.' is not supported"),
		(r#"{{.Vars.}}"#, "missing field name after '.'"),
		(r#"{{upper .OS}}"#, "function 'upper' is not supported"),
		(r#"{{eq trimV "x"}}"#, "function 'trimV' is only supported at the start of a command, write (trimV …)"),
		(r#"{{}}"#, "missing value for command"),
		(r#"{{.OS"#, "unclosed action"),
		(r#"{{.OS #}}"#, "unexpected '#' in action"),
		(r#"{{.OS .Arch}}"#, "can't give argument to non-function"),
		(r#"{{if .OS}}a"#, "unexpected end of template, expected {{end}}"),
		(r#"a{{end}}"#, "unexpected {{end}}"),
		(r#"a{{else}}"#, "unexpected {{else}}"),
		(r#"{{if .OS}}a{{else}}b{{else}}c{{end}}"#, "expected {{end}} after {{else}}"),
		(r#"{{if .OS}}a{{else with .OS}}b{{end}}"#, "'else with' is not supported"),
		(r#"{{range .Vars}}{{end}}"#, "keyword 'range' is not supported"),
		(r#"{{"a\x"}}"#, "escape '\\x' is not supported"),
		(r#"{{"a}}"#, "unterminated string"),
		(r#"{{`a}}"#, "unterminated raw string"),
		(r#"{{010}}"#, "number '010' is not supported"),
		(r#"{{1.5}}"#, "number '1' is not supported"),
		(r#"{{99999999999999999999}}"#, "number '99999999999999999999' is out of range"),
		(r#"{{nil}}"#, "unexpected keyword 'nil'"),
		(r#"{{eq nil 1}}"#, "keyword 'nil' is not supported"),
		(r#"{{-.GOOS}}"#, "unexpected '-', a trim marker needs a space as in {{- or -}}"),
		(r#"{{.GOOS-}}"#, "unexpected '-', a trim marker needs a space as in {{- or -}}"),
	];
	for (template, expected) in cases {
		let Err(AquaTemplateError::Parse { message, .. }) = AquaTemplate::parse(template) else {
			panic!("{template}");
		};
		assert_eq!(message, expected, "{template}");
	}
}

#[test]
fn rejects_at_render() {
	let cases = [
		(r#"{{.Version.Major}}"#, "can't evaluate field Major in type string"),
		(r#"{{(semver .Version).Build}}"#, "can't evaluate field Build in type semver"),
		(r#"{{and}}"#, "wrong number of args for and: want at least 1 got 0"),
		(r#"{{eq .OS}}"#, "missing argument for comparison"),
		(r#"{{eq .Version 1}}"#, "can't compare string with int"),
		(r#"{{index (splitList "." .Version) 9}}"#, "index out of range: 9"),
		(r#"{{index (splitList "." .Version) -1}}"#, "index out of range: -1"),
		(r#"{{index .Vars 1}}"#, "expected a string key, got int"),
		(r#"{{index .Version 0}}"#, "can't index item of type string with int"),
		(r#"{{semver "abc"}}"#, "invalid semantic version 'abc'"),
		(r#"{{semver "1.2.3-01"}}"#, "invalid semantic version '1.2.3-01'"),
		(r#"{{trimV}}"#, "wrong number of args for trimV: want 1 got 0"),
		(r#"{{trimV 1}}"#, "expected a string, got int"),
		(r#"{{.Version | .OS}}"#, "can't give argument to non-function"),
	];
	for (template, expected) in cases {
		let Err(AquaTemplateError::Render { message, .. }) = _render(template) else {
			panic!("{template}");
		};
		assert_eq!(message, expected, "{template}");
	}
	// the regex error appends the regex crate's own multi line message
	let Err(AquaTemplateError::Render { message, .. }) = _render(r#"{{regexFind "(" .Version}}"#) else {
		panic!("regexFind");
	};
	assert!(message.starts_with("invalid regex '(':\n"), "{message}");
}
