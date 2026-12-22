use indoc::formatdoc;
use outpost_aqua_registry::AquaRegistry;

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
