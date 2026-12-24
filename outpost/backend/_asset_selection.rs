use regex::regex;

use super::_backend::ArchiveFormat;

pub(super) fn select_with<'a>(names: impl IntoIterator<Item = &'a str>, target: &Target) -> Option<(usize, &'a str, ArchiveFormat)> {
	names
		.into_iter()
		.enumerate()
		.filter_map(|(index, name)| {
			let format = ArchiveFormat::from_name(name)?;
			let score = score(name, &format, target)?;
			Some((score, index, name, format))
		})
		.max_by(|(left_score, _, left, ..), (right_score, _, right, ..)| left_score.cmp(right_score).then_with(|| right.cmp(left)))
		.map(|(_, index, name, format)| (index, name, format))
}

fn score(name: &str, format: &ArchiveFormat, target: &Target) -> Option<i32> {
	let name = name.to_ascii_lowercase();
	if exclusion_matches(&name) {
		return None;
	}
	let mut score = if os_matches(&name, target.os) {
		128
	} else if os_libc_matches(&name, target.os) {
		64
	} else {
		return None;
	};
	if arch_matches(&name, target.arch)? {
		score += 32;
	}
	if libc_matches(&name, target.libc) {
		score += 16;
	} else if target.libc == "musl" && libc_matches(&name, "gnu") {
		// a glibc build does not run on musl, though a static musl build runs on glibc
		return None;
	} else if ["gnu", "musl", "msvc"].into_iter().any(|libc| libc_matches(&name, libc)) {
		// a name for another libc ranks below one that names none
		score -= 16;
	}
	score += match format {
		ArchiveFormat::TarZst => 9,
		ArchiveFormat::TarGz => 8,
		ArchiveFormat::TarXz => 7,
		ArchiveFormat::Zip => 6,
		ArchiveFormat::Tar => 5,
		ArchiveFormat::Zst => 4,
		ArchiveFormat::Gz => 3,
		ArchiveFormat::Xz => 2,
		ArchiveFormat::Raw => 1,
	};
	Some(score)
}

#[derive(Clone, Debug)]
pub(crate) struct Target {
	pub(crate) os: &'static str,
	pub(crate) arch: &'static str,
	pub(crate) libc: &'static str,
}

impl Target {
	pub(crate) fn current() -> Self {
		let libc = if cfg!(target_env = "gnu") {
			"gnu"
		} else if cfg!(target_env = "musl") {
			"musl"
		} else if cfg!(target_env = "msvc") {
			"msvc"
		} else {
			""
		};
		Self {
			os: std::env::consts::OS,
			arch: std::env::consts::ARCH,
			libc,
		}
	}
}

fn exclusion_matches(name: &str) -> bool {
	// cargo-dist names its updaters like magika-cli-x86_64-unknown-linux-gnu-update
	let metadata = regex!(r"[_.-](?:checksums?|sbom|sha256|sha512|update)$");
	// tool-setup.exe is an installer, but setup-tool.exe is a tool
	let installer = regex!(r".+(?:setup|installer).*\.exe$");
	metadata.is_match(name) || installer.is_match(name)
}

fn os_matches(name: &str, os: &str) -> bool {
	match os {
		"linux" => regex!(r"(?:\b|_)linux"),
		"macos" => regex!(r"(?:\b|_)(?:macos|darwin|osx|mac(?:\b|_))"),
		"windows" => regex!(r"(?:\b|_)(?:windows|win32|win64|win(?:\b|_|arm64))"),
		_ => return false,
	}
	.is_match(name)
}

fn os_libc_matches(name: &str, os: &str) -> bool {
	if ["linux", "macos", "windows"].into_iter().any(|other| other != os && os_matches(name, other)) {
		return false;
	}
	match os {
		"linux" => regex!(r"(?:\b|_)(?:gnu|musl)"),
		"windows" => regex!(r"(?:\b|_)(?:msvc|gnu|mingw)"),
		_ => return false,
	}
	.is_match(name)
}

fn arch_matches(name: &str, arch: &str) -> Option<bool> {
	let arm = regex!(r"(?:\b|_)(?:armv6|armv7|armhf)");
	let aarch64 = regex!(r"(?:\b|_)(?:aarch64|arm64|armv8|linuxarm64|winarm64)");
	let x86 = regex!(r"(?:\b|_)(?:x86|i686|i386|386|win32|msvc32|mingw32)");
	let x86_64 = regex!(r"(?:\b|_)(?:x86_64|x86-64|amd64|x64|linux64|osx64|win64|msvc64|mingw64)");
	let found = if aarch64.is_match(name) {
		Some("aarch64")
	} else if x86_64.is_match(name) {
		Some("x86_64")
	} else if x86.is_match(name) {
		Some("x86")
	} else if arm.is_match(name) {
		Some("arm")
	} else {
		None
	};
	match found {
		Some(found) if found != arch => None,
		Some(_) => Some(true),
		None => Some(false),
	}
}

fn libc_matches(name: &str, libc: &str) -> bool {
	match libc {
		"gnu" => regex!(r"(?:\b|_)(?:gnu|mingw)"),
		"musl" => regex!(r"(?:\b|_)musl"),
		"msvc" => regex!(r"(?:\b|_)msvc"),
		_ => return false,
	}
	.is_match(name)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn _target(os: &'static str, arch: &'static str, libc: &'static str) -> Target {
		Target { os, arch, libc }
	}

	#[test]
	fn selects_os_arch() {
		let targets = [
			_target("linux", "aarch64", "musl"),
			_target("linux", "x86_64", "gnu"),
			_target("macos", "aarch64", ""),
			_target("windows", "x86", "msvc"),
			_target("windows", "x86_64", "msvc"),
			_target("windows", "aarch64", "msvc"),
		];
		let names = [
			"tool-linux-arm64.tar.gz",
			"tool-linux-amd64.tar.gz",
			"tool-darwin-arm64.tar.gz",
			"tool-windows-i686.zip",
			"tool-win-x64.zip",
			"tool-win_arm64.zip",
		];
		let expected = [
			(0, "tool-linux-arm64.tar.gz", ArchiveFormat::TarGz),
			(1, "tool-linux-amd64.tar.gz", ArchiveFormat::TarGz),
			(2, "tool-darwin-arm64.tar.gz", ArchiveFormat::TarGz),
			(3, "tool-windows-i686.zip", ArchiveFormat::Zip),
			(4, "tool-win-x64.zip", ArchiveFormat::Zip),
			(5, "tool-win_arm64.zip", ArchiveFormat::Zip),
		];
		for (target, (index, name, format)) in targets.into_iter().zip(expected) {
			assert_eq!(select_with(names, &target), Some((index, name, format)), "{target:?}");
		}
	}

	#[test]
	fn selects_os_arch_matching_libc() {
		let targets = [
			_target("linux", "aarch64", "musl"),
			_target("linux", "x86_64", "gnu"),
			_target("linux", "x86", "gnu"),
			_target("macos", "aarch64", ""),
			_target("windows", "x86", "msvc"),
			_target("windows", "x86_64", "msvc"),
		];
		let names = [
			"tool-linux-arm64-gnu.tar.gz",
			"tool-linux-arm64-musl.tar.gz",
			"tool-linux-amd64-gnu.tar.gz",
			"tool-linux-amd64-musl.tar.gz",
			"tool-linux-i686-musl.tar.gz",
			"tool-linux-i686.tar.gz",
			"tool-darwin-arm64.tar.gz",
			"tool-windows-i686-msvc.zip",
			"tool-windows-i686-gnu.zip",
			"tool-windows-x86_64-msvc.zip",
			"tool-windows-x86_64-gnu.zip",
		];
		let expected = [
			(1, "tool-linux-arm64-musl.tar.gz", ArchiveFormat::TarGz),
			(2, "tool-linux-amd64-gnu.tar.gz", ArchiveFormat::TarGz),
			(5, "tool-linux-i686.tar.gz", ArchiveFormat::TarGz),
			(6, "tool-darwin-arm64.tar.gz", ArchiveFormat::TarGz),
			(7, "tool-windows-i686-msvc.zip", ArchiveFormat::Zip),
			(9, "tool-windows-x86_64-msvc.zip", ArchiveFormat::Zip),
		];
		for (target, (index, name, format)) in targets.into_iter().zip(expected) {
			assert_eq!(select_with(names, &target), Some((index, name, format)), "{target:?}");
		}
	}

	#[test]
	fn selects_libc_only() {
		let targets = [
			_target("linux", "x86_64", "musl"),
			_target("linux", "aarch64", "musl"),
			_target("linux", "x86_64", "gnu"),
			_target("windows", "x86", "msvc"),
			_target("windows", "x86_64", "msvc"),
		];
		let names = [
			"tool-musl.tar.gz", //
			"tool-gnu.tar.gz",
			"tool-msvc.zip",
			"tool-msvc32.zip",
			"tool-msvc64.zip",
		];
		let expected = [
			(0, "tool-musl.tar.gz", ArchiveFormat::TarGz), //
			(0, "tool-musl.tar.gz", ArchiveFormat::TarGz),
			(1, "tool-gnu.tar.gz", ArchiveFormat::TarGz),
			(3, "tool-msvc32.zip", ArchiveFormat::Zip),
			(4, "tool-msvc64.zip", ArchiveFormat::Zip),
		];
		for (target, (index, name, format)) in targets.into_iter().zip(expected) {
			assert_eq!(select_with(names, &target), Some((index, name, format)), "{target:?}");
		}
		// a glibc build is never selected for musl
		for target in [_target("linux", "x86_64", "musl"), _target("linux", "aarch64", "musl")] {
			assert_eq!(select_with(["tool-gnu.tar.gz"], &target), None, "{target:?}");
		}
	}

	#[test]
	fn selects_libc_windows_unnamed() {
		let targets = [
			_target("linux", "aarch64", "musl"),
			_target("linux", "x86_64", "gnu"),
			_target("macos", "aarch64", ""),
			_target("windows", "x86", "msvc"),
			_target("windows", "x86_64", "msvc"),
		];
		let names = [
			"tool-linux-arm64.tar.gz",
			"tool-linux-amd64.tar.gz",
			"tool-darwin-arm64.tar.gz",
			"tool-mingw32.zip",
			"tool-mingw64.zip",
			"tool-msvc32.zip",
			"tool-msvc64.zip",
		];
		let expected = [
			(0, "tool-linux-arm64.tar.gz", ArchiveFormat::TarGz),
			(1, "tool-linux-amd64.tar.gz", ArchiveFormat::TarGz),
			(2, "tool-darwin-arm64.tar.gz", ArchiveFormat::TarGz),
			(5, "tool-msvc32.zip", ArchiveFormat::Zip),
			(6, "tool-msvc64.zip", ArchiveFormat::Zip),
		];
		for (target, (index, name, format)) in targets.into_iter().zip(expected) {
			assert_eq!(select_with(names, &target), Some((index, name, format)), "{target:?}");
		}
	}

	#[test]
	fn selects_preferred_format() {
		let target = _target("linux", "x86_64", "gnu");
		// from least to most preferred
		let mut names = vec![
			"tool-linux-amd64",
			"tool-linux-amd64.xz",
			"tool-linux-amd64.gz",
			"tool-linux-amd64.zst",
			"tool-linux-amd64.tar",
			"tool-linux-amd64.zip",
			"tool-linux-amd64.tar.xz",
			"tool-linux-amd64.tar.gz",
			"tool-linux-amd64.tar.zst",
		];
		while let Some(expected) = names.last().copied() {
			let selected = select_with(names.iter().copied(), &target).map(|(_, name, _)| name);
			assert_eq!(selected, Some(expected));
			names.pop();
		}
		// a matching libc matters more than the format
		let names = ["tool-linux-amd64.tar.zst", "tool-linux-amd64-gnu"];
		assert_eq!(select_with(names, &target), Some((1, "tool-linux-amd64-gnu", ArchiveFormat::Raw)));
	}

	#[test]
	fn selects_first_on_tie() {
		let target = _target("linux", "x86_64", "gnu");
		let names = ["tool-linux-amd64-b.tar.gz", "tool-linux-amd64-a.tar.gz"];
		assert_eq!(select_with(names, &target), Some((1, "tool-linux-amd64-a.tar.gz", ArchiveFormat::TarGz)));
	}

	#[test]
	fn rejects_unsupported_formats() {
		let targets = [
			_target("linux", "x86_64", "gnu"),
			_target("macos", "aarch64", ""),
			_target("windows", "x86_64", "msvc"),
		];
		let names = [
			"tool-linux-amd64.deb",
			"tool-linux-amd64.rpm",
			"tool-darwin-arm64.pkg",
			"tool-windows-x86_64.msi",
			"tool-windows-x86_64.7z",
		];
		for target in targets {
			assert_eq!(select_with(names, &target), None, "{target:?}");
		}
	}

	#[test]
	fn rejects_excluded_assets() {
		let target = _target("linux", "x86_64", "gnu");
		let excluded = [
			"tool-linux-amd64-checksum",
			"tool-linux-amd64-checksums.txt",
			"tool-linux-amd64-sbom",
			"tool-linux-amd64-sha256",
			"tool-linux-amd64-sha512",
			"tool-linux-amd64-update",
			"tool-linux-amd64.tar.gz.asc",
			"tool-linux-amd64.tar.gz.pem",
			"tool-linux-amd64.tar.gz.sha256",
			"tool-linux-amd64.tar.gz.sha512",
			"tool-linux-amd64.tar.gz.sig",
		];
		assert_eq!(select_with(excluded, &target), None);
		// an archive among them is still selected
		let mut names = excluded.to_vec();
		names.push("tool-linux-amd64.tar.gz");
		assert_eq!(select_with(names, &target), Some((11, "tool-linux-amd64.tar.gz", ArchiveFormat::TarGz)));
	}

	#[test]
	fn rejects_windows_installers() {
		let target = _target("windows", "x86_64", "msvc");
		let names = ["tool-setup-windows-amd64.exe", "tool-windows-amd64-installer.exe"];
		assert_eq!(select_with(names, &target), None);
		// a tool named setup is not an installer
		let names = ["setup-envtest-windows-amd64.exe"];
		assert_eq!(select_with(names, &target), Some((0, "setup-envtest-windows-amd64.exe", ArchiveFormat::Raw)));
	}

	#[test]
	fn rejects_unmatched_os() {
		let target = _target("linux", "x86_64", "gnu");
		let names = ["tool-darwin-arm64.tar.gz", "tool-windows-x86_64.zip", "tool-msvc64.zip"];
		assert_eq!(select_with(names, &target), None);
	}

	#[test]
	fn rejects_foreign_os_with_libc_hint() {
		let target = _target("linux", "x86_64", "gnu");
		let names = ["tool-windows-gnu.zip", "tool-darwin-gnu.zip"];
		assert_eq!(select_with(names, &target), None);
	}

	#[test]
	fn rejects_win64_in_darwin64() {
		let windows = _target("windows", "x86_64", "msvc");
		let macos = _target("macos", "aarch64", "");
		let names = ["tool-darwin64-arm64.zip", "tool-darwin32-x86.zip"];
		assert_eq!(select_with(names, &windows), None);
		assert_eq!(select_with(names, &macos), Some((0, "tool-darwin64-arm64.zip", ArchiveFormat::Zip)));
	}

	#[test]
	fn rejects_foreign_arch() {
		// a name for another arch is rejected but a name without an arch is kept
		let linux_x86_64 = _target("linux", "x86_64", "gnu");
		let names = ["tool-linux-arm64.tar.gz", "tool-linux-x86.tar.gz"];
		assert_eq!(select_with(names, &linux_x86_64), None);
		let names = ["tool-linux.tar.gz"];
		assert_eq!(select_with(names, &linux_x86_64), Some((0, "tool-linux.tar.gz", ArchiveFormat::TarGz)));
		// x86_64 is not read as x86
		let linux_x86 = _target("linux", "x86", "gnu");
		let names = ["tool-linux-x86_64.tar.gz", "tool-linux-x86.tar.gz"];
		assert_eq!(select_with(names, &linux_x86), Some((1, "tool-linux-x86.tar.gz", ArchiveFormat::TarGz)));
		// win32 names the os so x64 decides the arch
		let windows_x86 = _target("windows", "x86", "msvc");
		let names = ["tool-win32-x64.zip", "tool-win32.zip"];
		assert_eq!(select_with(names, &windows_x86), Some((1, "tool-win32.zip", ArchiveFormat::Zip)));
	}
}
