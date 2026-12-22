use outpost_aqua_registry::{AquaExpr, AquaExprEnv, AquaExprError};

fn _evaluate(expression: &str) -> Result<bool, AquaExprError> {
	let env = AquaExprEnv::VersionConstraint {
		version: "v1.2.3",
		semver: "1.2.3",
	};
	AquaExpr::parse(expression, &env)?.evaluate(&env)
}

fn _evaluate_filter(expression: &str) -> Result<bool, AquaExprError> {
	let env = AquaExprEnv::VersionFilter { version: "cli-v1.2.3" };
	AquaExpr::parse(expression, &env)?.evaluate(&env)
}

#[test]
fn evaluates_variables() {
	let cases = [
		(r#"Version == "v1.2.3""#, true),
		(r#"SemVer == "1.2.3""#, true),
		(r#"Version == SemVer"#, false),
	];
	for (expression, expected) in cases {
		assert_eq!(_evaluate(expression).unwrap_or_else(|error| panic!("{error}")), expected, "{expression}");
	}
	assert!(_evaluate_filter(r#"Version == "cli-v1.2.3""#).unwrap());
}

#[test]
fn evaluates_functions() {
	let cases = [
		(r#"semver(">=1.0.0")"#, true),
		(r#"semver("<1.0.0")"#, false),
		(r#"semverWithVersion(">=2.0.0", "2.1.0")"#, true),
		(r#"semverWithVersion(">=2.0.0", Version)"#, false),
		(r#"trimPrefix(Version, "v") == SemVer"#, true),
		(r#"trimPrefix(Version, "x") == Version"#, true),
		(r#"any(["a", "b"], {# == "b"})"#, true),
		(r#"any(["a", "b"], {# == "c"})"#, false),
		(r#"any([], {# == "a"})"#, false),
		(r#"any(["a", true], {# matches "^a"})"#, true), // short circuits before true, which can't be matched
		(r#"any([["a"], ["b"]], {any(#, {# == "b"})})"#, true),
	];
	for (expression, expected) in cases {
		assert_eq!(_evaluate(expression).unwrap_or_else(|error| panic!("{error}")), expected, "{expression}");
	}
	let cases = [
		(r#"semver(">=0.0.0")"#, false),
		(r#"semverWithVersion(">=1.0.0", trimPrefix(Version, "cli-"))"#, true),
	];
	for (expression, expected) in cases {
		assert_eq!(_evaluate_filter(expression).unwrap_or_else(|error| panic!("{error}")), expected, "{expression}");
	}
}

#[test]
fn evaluates_operators() {
	let cases = [
		(r#"!false"#, true),
		(r#"not true"#, false),
		(r#"!(Version == SemVer)"#, true),
		(r#"!true == false"#, true),
		(r#"true || false"#, true),
		(r#"false or false"#, false),
		(r#"true || true && false"#, true),
		(r#"true || semver("bad")"#, true), // short circuits before a failing semver
		(r#"true && false"#, false),
		(r#"true and true"#, true),
		(r#"false && true || true"#, true),
		(r#"false && semver("bad")"#, false),
		(r#"Version != SemVer"#, true),
		(r#"Version == "v1.2.3""#, true),
		(r#"SemVer in ["1.2.3", "2.0.0"]"#, true),
		(r#""x" in []"#, false),
		(r#"Version not in ["v1"]"#, true),
		(r#""a" == "a" not in [false]"#, true), // not in has the same precedence as ==, so the left one applies first
		(r#"Version matches "^v[0-9]""#, true),
		(r#"Version matches SemVer"#, true),
		(r#"Version not matches "^1""#, true),
		(r#"Version contains "2.3""#, true),
		(r#"Version not contains "x""#, true),
		(r#"Version startsWith "v""#, true),
		(r#"Version not startsWith "1""#, true),
		(r#"Version endsWith ".3""#, true),
		(r#"Version not endsWith ".3""#, false),
	];
	for (expression, expected) in cases {
		assert_eq!(_evaluate(expression).unwrap_or_else(|error| panic!("{error}")), expected, "{expression}");
	}
}

#[test]
fn evaluates_literals() {
	let cases = [
		(r#""a" == 'a'"#, true),
		(r#"`a` == "a""#, true),
		(r#"'a\'b' == "a'b""#, true),
		(r#""a\"b" == 'a"b'"#, true),
		(r#""a\\b" == `a\b`"#, true),
		(r#""\n\t\r" matches "^\\n\\t\\r$""#, true),
		("\"a\rb\" == \"a\\nb\"", true), // a carriage return in a string is read as a newline
		(r#"`a``b` == "a`b""#, true),
		(r#"true"#, true),
		(r#"false"#, false),
		(r#""true" == true"#, false),
		(r#"[] == []"#, true),
		(r#"["a", "b",] == ["a", "b"]"#, true),
		(r#"["a"] == ["a", "b"]"#, false),
	];
	for (expression, expected) in cases {
		assert_eq!(_evaluate(expression).unwrap_or_else(|error| panic!("{error}")), expected, "{expression}");
	}
}

#[test]
fn evaluates_let() {
	let cases = [
		(r#"let v = trimPrefix(Version, "v"); v == SemVer"#, true),
		(r#"let a = "x"; let b = a; b == "x""#, true),
		(r#"let wanted = "b"; any(["a", "b"], {# == wanted})"#, true),
		(r#"(let a = true; a) && true"#, true),
	];
	for (expression, expected) in cases {
		assert_eq!(_evaluate(expression).unwrap_or_else(|error| panic!("{error}")), expected, "{expression}");
	}
}

#[test]
fn compares_versions() {
	let cases = [
		(">=0.0.0", "0123456789abcdef0123456789abcdef01234567", false), // a commit hash never matches, even one that parses as a version
		("=1.2.3", "latest", false),
		(">=1.0.0", "cli-1.2.3", false),
		("=1", "9999999999999999999", false), // a segment past the i64 max can't be parsed
		("=1.2.3", "v1.2.3", true),
		("=1.2", "1.2.0", true),
		("=1", "1.0.0", true),
		("=1.2.3", "1.2.3+build.5", true),
		(">=1.0.0,<2.0.0", "1.2.3", true),
		(">=1.0.0,<1.2.0", "1.2.3", false),
		(">=1.2.3", "1.2.3", true),
		(">=1.2.4", "1.2.3", false),
		("<=1.2.3", "1.2.3", true),
		("!=1.2.3", "1.2.3", false),
		(">1.2.2", "1.2.3", true),
		("<1.2.3", "1.2.3", false),
		("=1.2.3", "1.2.3", true),
		(">= 1.0.0, < 2.0.0", "1.2.3", true), // spaces around an operator and a comma are allowed
		(">=latest", "1.2.3", false),
		("=v1.2.3", "1.2.3", true),
		("<1.2.3", "1.2.3-rc.1", true),
		("<1.2.3", "1.2.3beta", true),
		("<1.2.3-rc.1", "1.2.3-rc", true), // a missing prerelease part is less than a number
		(">1.2.3-rc.a", "1.2.3-rc", true), // a missing prerelease part is greater than text
		("<1.2.3-alpha", "1.2.3-1", true),
		("<1.2.3-beta", "1.2.3-alpha", true),
		("<1.2.3-rc.2", "1.2.3-rc.1", true),
		("<1.2.3-rc.10", "1.2.3-rc.2", true),
		("=1.2.3-01", "1.2.3-1", false), // 01 and 1 are different prerelease parts
		("=1.2.3", "1.2.3.0", true),
		(">1.2.3", "1.2.3.1", true),
		("=1.0.0", "1.0.0.0-beta", true), // a prerelease is ignored when the segment counts differ
	];
	for (constraint, version, expected) in cases {
		let expression = format!("semverWithVersion({constraint:?}, {version:?})");
		assert_eq!(_evaluate(&expression).unwrap_or_else(|error| panic!("{error}")), expected, "{expression}");
	}
}

#[test]
fn rejects_at_parse() {
	#[rustfmt::skip]
	let cases = [
		(r#"Foo"#, "unknown name 'Foo'"),
		(r#"upper(Version)"#, "function 'upper' is not supported"),
		(r#"semver()"#, "wrong number of args for semver: want 1 got 0"),
		(r#"semver(">=1", "x")"#, "wrong number of args for semver: want 1 got 2"),
		(r#"trimPrefix(Version)"#, "wrong number of args for trimPrefix: want 2 got 1"),
		(r#"any(["a"], # == "a")"#, "unexpected Pointer, expected LeftBrace"),
		(r#"# == "a""#, "'#' is only allowed inside a predicate"),
		(r#"any(["a"], {#index == "a"})"#, "'#index' is not supported"),
		(r#"Version | SemVer"#, "unexpected '|'"),
		(r#"true & false"#, "unexpected '&'"),
		(r#"Version =="#, "unexpected end of expression"),
		(r#"Version = "x""#, "unexpected Assign"),
		(r#"Version not == SemVer"#, "unexpected Equal after not"),
		(r#"(Version == "x""#, "unexpected Eof, expected RightParen"),
		(r#"Version SemVer"#, "unexpected Name(\"SemVer\")"),
		(r#""a"#, "unterminated string"),
		(r#"'a"#, "unterminated string"),
		(r#"`a"#, "unterminated raw string"),
		(r#""a\x""#, "escape '\\x' is not supported"),
		("\"a\nb\"", "unterminated string"),
		(r#"Version == 1"#, "numbers are not supported"),
		(r#"Version == .5"#, "numbers are not supported"),
		(r#"Version == nil"#, "keyword 'nil' is not supported"),
		(r#"if true"#, "keyword 'if' is not supported"),
		(r#"else"#, "keyword 'else' is not supported"),
		(r#"let Version = "x"; true"#, "cannot redeclare 'Version'"),
		(r#"let semver = "x"; true"#, "cannot redeclare 'semver'"),
		(r#"let any = "x"; true"#, "cannot redeclare 'any'"),
		(r#"let a = true; let a = false; a"#, "cannot redeclare 'a'"),
		(r#"let a = a; true"#, "unknown name 'a'"),
		(r#"let a = true a"#, "unexpected Name(\"a\"), expected Semicolon"),
		(r#"(let a = true; a) && a"#, "unknown name 'a'"),
		(r#"true && let a = true; a"#, "unexpected Let"),
	];
	for (expression, expected) in cases {
		let Err(AquaExprError::Parse { message, .. }) = _evaluate(expression) else {
			panic!("{expression}");
		};
		assert_eq!(message, expected, "{expression}");
	}
	let Err(AquaExprError::Parse { message, .. }) = _evaluate_filter(r#"SemVer == "1.2.3""#) else {
		panic!("SemVer");
	};
	assert_eq!(message, "unknown name 'SemVer'");
	// a literal pattern is compiled when parsing
	let Err(AquaExprError::Parse { message, .. }) = _evaluate(r#"Version matches "(""#) else {
		panic!("matches");
	};
	assert!(message.starts_with("invalid regex '(':\n"), "{message}");
}

#[test]
fn rejects_at_evaluate() {
	#[rustfmt::skip]
	let cases = [
		(r#"Version"#, "expected a bool, got string"),
		(r#"semver(true)"#, "semver only takes strings"),
		(r#"semver("1.2.3")"#, "'1.2.3' has no operator, use one of >=, <=, !=, >, <, ="),
		(r#"semver(">=1,2")"#, "'2' has no operator, use one of >=, <=, !=, >, <, ="),
		(r#"semverWithVersion("=1", true)"#, "semverWithVersion only takes strings"),
		(r#"trimPrefix(true, "x") == "x""#, "expected a string, got bool"),
		(r#"any(Version, {#})"#, "expected a list, got string"),
		(r#"any(["a"], {#})"#, "expected a bool, got string"),
		(r#"!Version"#, "expected a bool, got string"),
		(r#"Version && true"#, "expected a bool, got string"),
		(r#""a" in Version"#, "expected a list, got string"),
		(r#"true matches "a""#, "expected a string, got bool"),
		(r#"true contains "a""#, "expected a string, got bool"),
		(r#"["a"]"#, "expected a bool, got list"),
	];
	for (expression, expected) in cases {
		let Err(AquaExprError::Evaluate { message, .. }) = _evaluate(expression) else {
			panic!("{expression}");
		};
		assert_eq!(message, expected, "{expression}");
	}
	// a pattern from a variable is only compiled when evaluating
	let Err(AquaExprError::Evaluate { message, .. }) = _evaluate(r#"let pattern = "("; Version matches pattern"#) else {
		panic!("matches");
	};
	assert!(message.starts_with("invalid regex '(':\n"), "{message}");
}
