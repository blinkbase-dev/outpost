use std::collections::BTreeMap;

use indoc::formatdoc;
use outpost_aqua_registry::{AquaArch, AquaAsset, AquaOs, AquaPackageError, AquaPlatform, AquaRegistry};

// the package is found by an alias, so it needs no fixed name
pub fn asset(package: &str, version: &str, os: AquaOs, arch: AquaArch) -> Result<Option<AquaAsset>, AquaPackageError> {
	let package = package.replace('\n', "\n    ");
	let yaml = formatdoc! {"
	packages:
	  - aliases:
	      - name: alias
	    {package}
	"};
	let registry = AquaRegistry::parse(&yaml).unwrap();
	let platform = AquaPlatform { os, arch, variants: &[] };
	registry.package("alias").unwrap().asset(version, &platform, &BTreeMap::new())
}
