use std::collections::BTreeMap;
use std::path::PathBuf;

use sha2::{Digest, Sha256};

use super::github::tag_component;
use crate::tools::lock::NpmPackage;

// the same version can have different dependencies so the folder name includes their hash
pub(crate) fn install_path(name: &str, version: &str, packages: &BTreeMap<String, NpmPackage>) -> PathBuf {
	let name = name.trim_start_matches('@').to_ascii_lowercase().replace(['-', '.', '/'], "_");
	let packages = serde_json::to_vec(packages).expect("npm packages have string keys");
	let digest = Sha256::digest(packages);
	let hash: String = digest.iter().take(4).map(|byte| format!("{byte:02x}")).collect();
	PathBuf::from(format!("npm_{name}")).join(format!("{}-{hash}", tag_component(version)))
}

pub(crate) fn search_paths() -> Vec<PathBuf> {
	vec![PathBuf::from("node_modules").join(".bin")]
}
