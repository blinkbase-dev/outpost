use std::collections::BTreeMap;

use indoc::formatdoc;
use outpost_aqua_registry::{AquaArch, AquaAsset, AquaOs, AquaPackageError, AquaPlatform, AquaRegistry};

// the package is found by an alias, so its name can be anything, but it needs a name or a repository
pub fn registry(package: &str) -> AquaRegistry {
	let package = package.replace('\n', "\n    ");
	let yaml = formatdoc! {"
	packages:
	  - aliases:
	      - name: alias
	    {package}
	"};
	AquaRegistry::parse(&yaml).unwrap()
}

pub fn asset(package: &str, version: &str, os: AquaOs, arch: AquaArch) -> Result<Option<AquaAsset>, AquaPackageError> {
	let platform = AquaPlatform { os, arch, variants: &[] };
	registry(package).package("alias").unwrap().asset(version, &platform, &BTreeMap::new())
}
