use regex::regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ArchiveFormat {
	Raw,
	Gz,
	Xz,
	Zst,
	Tar,
	TarGz,
	TarXz,
	TarZst,
	Zip,
}

impl ArchiveFormat {
	pub(crate) fn from_name(name: &str) -> Option<Self> {
		let name = name.to_ascii_lowercase();
		if name.ends_with(".tar") {
			Some(Self::Tar)
		} else if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
			Some(Self::TarGz)
		} else if name.ends_with(".tar.xz") || name.ends_with(".txz") {
			Some(Self::TarXz)
		} else if name.ends_with(".tar.zst") || name.ends_with(".tzst") {
			Some(Self::TarZst)
		} else if name.ends_with(".gz") {
			Some(Self::Gz)
		} else if name.ends_with(".xz") {
			Some(Self::Xz)
		} else if name.ends_with(".zst") {
			Some(Self::Zst)
		} else if name.ends_with(".zip") {
			Some(Self::Zip)
		} else if name.ends_with(".exe") || !regex!(r"\.[0-9]*[a-z][a-z0-9]*$").is_match(&name) {
			// a raw binary has no extension, but its name can end with a version such as 1.2.3
			Some(Self::Raw)
		} else {
			None
		}
	}

	pub(crate) fn is_single_file(&self) -> bool {
		match self {
			Self::Raw | Self::Gz | Self::Xz | Self::Zst => true,
			Self::Tar | Self::TarGz | Self::TarXz | Self::TarZst | Self::Zip => false,
		}
	}
}

pub(super) fn version_slug(version: &str) -> String {
	let version = version.strip_prefix('v').filter(|rest| !rest.is_empty()).unwrap_or(version).to_lowercase();
	let version = regex!(r"[^a-z0-9_.+]").replace_all(&version, "_").into_owned();
	// '.' and '..' would resolve outside the version directory
	if version == "." || version.is_empty() {
		"_".to_owned()
	} else if version == ".." {
		"__".to_owned()
	} else {
		version
	}
}

pub(super) fn hash_suffix(content: impl AsRef<[u8]>) -> String {
	Sha256::digest(content).iter().take(4).map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn detects_archive_formats() {
		assert_eq!(ArchiveFormat::from_name("tool-linux.tar"), Some(ArchiveFormat::Tar));
		assert_eq!(ArchiveFormat::from_name("tool-linux.tar.gz"), Some(ArchiveFormat::TarGz));
		assert_eq!(ArchiveFormat::from_name("tool-linux.tgz"), Some(ArchiveFormat::TarGz));
		assert_eq!(ArchiveFormat::from_name("tool-linux.tar.xz"), Some(ArchiveFormat::TarXz));
		assert_eq!(ArchiveFormat::from_name("tool-linux.txz"), Some(ArchiveFormat::TarXz));
		assert_eq!(ArchiveFormat::from_name("tool-linux.tar.zst"), Some(ArchiveFormat::TarZst));
		assert_eq!(ArchiveFormat::from_name("tool-linux.tzst"), Some(ArchiveFormat::TarZst));
		assert_eq!(ArchiveFormat::from_name("tool-linux.gz"), Some(ArchiveFormat::Gz));
		assert_eq!(ArchiveFormat::from_name("tool-linux.xz"), Some(ArchiveFormat::Xz));
		assert_eq!(ArchiveFormat::from_name("tool-linux.zst"), Some(ArchiveFormat::Zst));
		assert_eq!(ArchiveFormat::from_name("tool-windows.zip"), Some(ArchiveFormat::Zip));
		assert_eq!(ArchiveFormat::from_name("tool-windows.exe"), Some(ArchiveFormat::Raw));
		assert_eq!(ArchiveFormat::from_name("tool-1.2.3-linux-x86_64"), Some(ArchiveFormat::Raw));
		assert_eq!(ArchiveFormat::from_name("tool-linux.deb"), None);
		assert_eq!(ArchiveFormat::from_name("tool-windows.7z"), None);
	}
}
