use percent_encoding::{AsciiSet, CONTROLS};
use serde::{Deserialize, Serialize};

// only characters that cannot appear literally in a path segment are encoded
pub(crate) const PATH_SEGMENT: &AsciiSet = &CONTROLS
	.add(b' ')
	.add(b'"')
	.add(b'#')
	.add(b'%')
	.add(b'/')
	.add(b'<')
	.add(b'>')
	.add(b'?')
	.add(b'[')
	.add(b'\\')
	.add(b']')
	.add(b'^')
	.add(b'`')
	.add(b'{')
	.add(b'|')
	.add(b'}');

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ArchiveFormat {
	TarGz,
	TarXz,
	TarZst,
	Zip,
}

impl ArchiveFormat {
	pub(crate) fn from_name(name: &str) -> Option<Self> {
		let name = name.to_ascii_lowercase();
		if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
			Some(Self::TarGz)
		} else if name.ends_with(".tar.xz") || name.ends_with(".txz") {
			Some(Self::TarXz)
		} else if name.ends_with(".tar.zst") || name.ends_with(".tzst") {
			Some(Self::TarZst)
		} else if name.ends_with(".zip") {
			Some(Self::Zip)
		} else {
			None
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn detects_archive_formats() {
		assert_eq!(ArchiveFormat::from_name("tool-linux.tar.gz"), Some(ArchiveFormat::TarGz));
		assert_eq!(ArchiveFormat::from_name("tool-linux.tgz"), Some(ArchiveFormat::TarGz));
		assert_eq!(ArchiveFormat::from_name("tool-linux.tar.xz"), Some(ArchiveFormat::TarXz));
		assert_eq!(ArchiveFormat::from_name("tool-linux.txz"), Some(ArchiveFormat::TarXz));
		assert_eq!(ArchiveFormat::from_name("tool-linux.tar.zst"), Some(ArchiveFormat::TarZst));
		assert_eq!(ArchiveFormat::from_name("tool-linux.tzst"), Some(ArchiveFormat::TarZst));
		assert_eq!(ArchiveFormat::from_name("tool-windows.zip"), Some(ArchiveFormat::Zip));
		assert_eq!(ArchiveFormat::from_name("tool-linux.deb"), None);
	}
}
