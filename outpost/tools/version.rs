use std::fmt;

use regex::regex;
use semver::Version as Semver;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) enum Version {
	Latest,
	Prefix(Prefix),
	Exact(String),
}

impl Version {
	pub(crate) fn parse(input: &str) -> Self {
		let input = input.trim();
		let exact = input.strip_prefix('=');
		Self::_parse(exact.unwrap_or(input), exact.is_some())
	}

	// the exact marker leads the whole value, as in =cli/1.2.3
	pub(crate) fn parse_with_lane(input: &str) -> (&str, Option<Self>) {
		let input = input.trim();
		let exact = input.strip_prefix('=');
		let (lane, value) = split_lane(exact.unwrap_or(input));
		(lane, (!value.is_empty()).then(|| Self::_parse(value, exact.is_some())))
	}

	pub(crate) fn display_with_lane(&self, lane: &str) -> String {
		let version = self.to_string();
		match version.strip_prefix('=') {
			Some(value) => format!("={lane}{value}"),
			None => format!("{lane}{version}"),
		}
	}

	// bare numbers are prefixes so only the marker pins a numeric version
	fn _parse(value: &str, exact: bool) -> Self {
		if exact {
			Self::Exact(value.to_owned())
		} else if value == "latest" {
			Self::Latest
		} else if let Some(prefix) = Prefix::parse(value) {
			Self::Prefix(prefix)
		} else {
			Self::Exact(value.to_owned())
		}
	}
}

impl fmt::Display for Version {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Latest => f.write_str("latest"),
			Self::Prefix(prefix) => write!(f, "{prefix}"),
			// print = when the value alone would read back as a different version
			Self::Exact(value) if Self::parse(value) != *self => write!(f, "={value}"),
			Self::Exact(value) => f.write_str(value),
		}
	}
}

impl Serialize for Version {
	fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
	where
		S: Serializer,
	{
		serializer.serialize_str(&self.to_string())
	}
}

impl<'de> Deserialize<'de> for Version {
	fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
	where
		D: Deserializer<'de>,
	{
		Ok(Self::parse(&String::deserialize(deserializer)?))
	}
}

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct Prefix {
	parts: Vec<u64>,
}

impl Prefix {
	fn parse(input: &str) -> Option<Self> {
		input
			.split('.')
			.map(|part| {
				// u64 parsing accepts +2, so a part must be all digits to count as a number
				if part.bytes().all(|byte| byte.is_ascii_digit()) {
					part.parse().ok()
				} else {
					None
				}
			})
			.collect::<Option<Vec<_>>>()
			.map(|parts| Self { parts })
	}

	// java fetches releases by the first part and matches all parts against version data
	pub(crate) fn parts(&self) -> &[u64] {
		&self.parts
	}

	// a prefix longer than three parts matches nothing
	pub(crate) fn matches_semver(&self, tag: &str) -> Option<Semver> {
		let version = tag_version(tag)?;
		[version.major, version.minor, version.patch].starts_with(&self.parts).then_some(version)
	}
}

impl fmt::Display for Prefix {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		for (index, part) in self.parts.iter().enumerate() {
			if index > 0 {
				write!(f, ".")?;
			}
			write!(f, "{part}")?;
		}
		Ok(())
	}
}

pub(crate) fn split_lane(input: &str) -> (&str, &str) {
	match regex!(r"^(?:(?<lane>.*?[_@/-]))?(?<version>v?[0-9].*|latest)?$").captures(input) {
		Some(captures) => {
			let lane = captures.name("lane").map_or("", |lane| lane.as_str());
			let version = captures.name("version").map_or("", |version| version.as_str());
			(lane, version)
		}
		None => ("", input),
	}
}

pub(crate) fn tag_version(tag: &str) -> Option<Semver> {
	let tag = tag.strip_prefix('v').unwrap_or(tag);
	if let Ok(version) = Semver::parse(tag) {
		return Some(version);
	}
	let parts: Vec<u64> = tag.split('.').map(str::parse).collect::<Result<_, _>>().ok()?;
	if parts.len() > 3 {
		return None;
	}
	Some(Semver::new(parts[0], parts.get(1).copied().unwrap_or(0), parts.get(2).copied().unwrap_or(0)))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn parses_latest() {
		assert_eq!(Version::parse("latest"), Version::Latest);
	}

	#[test]
	fn parses_and_displays_prefixes() {
		for (input, parts, displayed) in [
			("2", vec![2], "2"),
			("2.20", vec![2, 20], "2.20"),
			("2.20.1", vec![2, 20, 1], "2.20.1"),
			("2.20.1.0", vec![2, 20, 1, 0], "2.20.1.0"),
		] {
			let version = Version::parse(input);
			assert_eq!(version, Version::Prefix(Prefix { parts }), "{input}");
			assert_eq!(version.to_string(), displayed, "{input}");
			// the lock stores the printed form, so it must parse back to the same version
			assert_eq!(Version::parse(displayed), version, "{input}");
		}
	}

	#[test]
	fn parses_and_displays_exact_versions() {
		// the marker is printed only when the value alone would read back as a different version
		for (input, value, displayed) in [
			("+2", "+2", "+2"),
			("=2.20.1", "2.20.1", "=2.20.1"),
			("==2.20.1", "=2.20.1", "==2.20.1"),
			("=latest", "latest", "=latest"),
			("=v2", "v2", "v2"),
			("2.20.1-rc.1", "2.20.1-rc.1", "2.20.1-rc.1"),
			("2.x", "2.x", "2.x"),
			("nightly", "nightly", "nightly"),
			("release-2.20.1", "release-2.20.1", "release-2.20.1"),
			("v2.20.1", "v2.20.1", "v2.20.1"),
			("v2", "v2", "v2"),
		] {
			let version = Version::parse(input);
			assert_eq!(version, Version::Exact(value.to_owned()), "{input}");
			assert_eq!(version.to_string(), displayed, "{input}");
			// the lock stores the printed form, so it must parse back to the same version
			assert_eq!(Version::parse(displayed), version, "{input}");
		}
	}

	#[test]
	fn parses_and_displays_exact_lanes() {
		// the marker leads the lane, as in =cli/1.2.3
		for (input, lane, value, displayed) in [
			("=1.2.3", "", "1.2.3", "=1.2.3"),
			("=cli/latest", "cli/", "latest", "=cli/latest"),
			("=cli/1.2.3", "cli/", "1.2.3", "=cli/1.2.3"),
			("cli/v1.2.3", "cli/", "v1.2.3", "cli/v1.2.3"),
		] {
			let version = Version::Exact(value.to_owned());
			assert_eq!(Version::parse_with_lane(input), (lane, Some(version.clone())), "{input}");
			assert_eq!(version.display_with_lane(lane), displayed, "{input}");
			// the lock stores the lane and version apart, but labels and specs use the joined form
			assert_eq!(Version::parse_with_lane(displayed), (lane, Some(version)), "{input}");
		}
		// a marker or lane without a version has nothing to parse
		assert_eq!(Version::parse_with_lane("=cli/"), ("cli/", None));
	}

	#[test]
	fn matches_leading_components() {
		assert!(Prefix { parts: vec![2] }.matches_semver("v2.20.1").is_some());
		assert!(Prefix { parts: vec![2] }.matches_semver("2.0.0").is_some());
		assert!(Prefix { parts: vec![2] }.matches_semver("3.0.0").is_none());

		assert!(Prefix { parts: vec![2, 20] }.matches_semver("v2.20.1").is_some());
		assert!(Prefix { parts: vec![2, 20] }.matches_semver("v2.200.1").is_none());
		assert!(Prefix { parts: vec![2, 20] }.matches_semver("v2.21.0").is_none());
	}

	#[test]
	fn matches_prerelease_and_build_metadata() {
		let version = Prefix { parts: vec![2, 20] }.matches_semver("v2.20.1-rc.1").unwrap();
		assert_eq!(version.pre.as_str(), "rc.1");
		let version = Prefix { parts: vec![2, 20] }.matches_semver("v2.20.1+build.5").unwrap();
		assert_eq!(version.build.as_str(), "build.5");
	}

	#[test]
	fn matches_non_semver_numeric_tags() {
		assert_eq!(Prefix { parts: vec![2, 20] }.matches_semver("v2.20").unwrap(), Semver::new(2, 20, 0));
		assert_eq!(Prefix { parts: vec![2] }.matches_semver("v02").unwrap(), Semver::new(2, 0, 0));
		assert_eq!(Prefix { parts: vec![2] }.matches_semver("02").unwrap(), Semver::new(2, 0, 0));
	}

	#[test]
	fn rejects_extra_components() {
		assert!(Prefix { parts: vec![2, 20, 1, 0] }.matches_semver("v2.20.1").is_none());
	}

	#[test]
	fn rejects_unparsable_tags() {
		for tag in ["nightly", "2.20.1.0", "v", ""] {
			assert!(Prefix { parts: vec![2] }.matches_semver(tag).is_none(), "{tag}");
		}
	}

	#[test]
	fn splits_lanes() {
		assert_eq!(split_lane("1.2.3"), ("", "1.2.3"));
		assert_eq!(split_lane("latest"), ("", "latest"));
		assert_eq!(split_lane("cli/1.2.3"), ("cli/", "1.2.3"));
		assert_eq!(split_lane("cli/latest"), ("cli/", "latest"));
		assert_eq!(split_lane("cli/"), ("cli/", ""));
		assert_eq!(split_lane("cli"), ("", "cli"));
		// lanes may contain separators and digits that do not follow a separator
		assert_eq!(split_lane("cli-nightly-1.0.0"), ("cli-nightly-", "1.0.0"));
		assert_eq!(split_lane("cli2-1.0.0"), ("cli2-", "1.0.0"));
		assert_eq!(split_lane("2024/1.0.0"), ("2024/", "1.0.0"));
		assert_eq!(split_lane("cli-nightly-latest"), ("cli-nightly-", "latest"));
		assert_eq!(split_lane("cli-nightly/"), ("cli-nightly/", ""));
		assert_eq!(split_lane("cli@1.2.3"), ("cli@", "1.2.3"));
		// a digit right after a separator is read as the version
		assert_eq!(split_lane("cli-2-1.0.0"), ("cli-", "2-1.0.0"));
		assert_eq!(split_lane("cli-v2-1.0.0"), ("cli-", "v2-1.0.0"));
		assert_eq!(split_lane("cli_20-1.0.0"), ("cli_", "20-1.0.0"));
	}
}
