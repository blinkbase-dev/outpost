use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use super::catalog::Catalog;
use super::lock::LockedTool;
use super::tool_request::RequestedTool;

pub(crate) fn report(catalog: &Catalog<'_>, tools_dir: &Path) -> Report {
	let requests = catalog.requests();
	let mut requested_entries = HashSet::with_capacity(requests.len());
	let mut requested = Vec::with_capacity(requests.len());
	let mut checked: HashMap<PathBuf, bool> = HashMap::with_capacity(requests.len());
	for request in requests {
		let identity = request.tool.identity();
		requested_entries.insert((&request.lock_path, identity.clone()));
		let (install_state, version) = match catalog.lock_for(&request.lock_path, identity) {
			Some(locked) => {
				let install_state = if _installed_cached(&mut checked, tools_dir, locked.install_path(catalog.target())) {
					InstallState::Installed
				} else {
					InstallState::Missing
				};
				(install_state, Some(locked.version().to_owned()))
			}
			None => (InstallState::Missing, None),
		};
		requested.push(ToolStatus {
			config_path: request.config_path.clone(),
			install_state,
			version,
			tool: request.tool.clone(),
		});
	}
	// a locked tool is unrequested unless a config using the same lock asks for it
	let mut unrequested = Vec::new();
	for (path, lock) in catalog.locks().iter() {
		for tool in &lock.tools {
			if !requested_entries.contains(&(path, tool.identity())) {
				unrequested.push(tool.clone());
			}
		}
	}
	Report { requested, unrequested }
}

pub(crate) struct Report {
	pub(crate) requested: Vec<ToolStatus>,
	pub(crate) unrequested: Vec<LockedTool>,
}

#[derive(Debug, PartialEq)]
pub(crate) struct ToolStatus {
	pub(crate) config_path: PathBuf,
	pub(crate) install_state: InstallState,
	pub(crate) version: Option<String>,
	pub(crate) tool: RequestedTool,
}

#[derive(Debug, PartialEq)]
pub(crate) enum InstallState {
	Installed,
	Missing,
}

fn _installed_cached(cache: &mut HashMap<PathBuf, bool>, tools_dir: &Path, install_path: PathBuf) -> bool {
	*cache
		.entry(install_path)
		.or_insert_with_key(|install_path| tools_dir.join(install_path).exists())
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::backend::_fixtures::{gh_identity, gh_lock, gh_request, locks};
	use crate::tools::lock::LockTarget;
	use crate::tools::tool_request::ToolRequest;

	fn _status(request: &ToolRequest, install_state: InstallState, version: Option<&str>) -> ToolStatus {
		ToolStatus {
			config_path: request.config_path.clone(),
			install_state,
			version: version.map(str::to_owned),
			tool: request.tool.clone(),
		}
	}

	#[test]
	fn reports_installed_and_missing_requests() {
		let dir = tempfile::tempdir().unwrap();
		let tools = dir.path().join("tools");
		std::fs::create_dir_all(tools.join("github_owner_repo/1.2.3")).unwrap();
		let identity = gh_identity("owner/repo", "1.2.3");
		let locks = locks(vec![gh_lock(identity.clone(), "v1.2.3").into()]);
		let requests = vec![gh_request(identity), gh_request(gh_identity("owner/other", "2.0.0"))];
		let report = report(&Catalog::new(LockTarget::X86_64LinuxGnu, &locks, &requests), &tools);
		assert_eq!(report.requested, vec![
			_status(&requests[0], InstallState::Installed, Some("v1.2.3")),
			_status(&requests[1], InstallState::Missing, None),
		]);
		assert!(report.unrequested.is_empty());
	}

	#[test]
	fn reports_stale_lock_entry_with_tag() {
		let dir = tempfile::tempdir().unwrap();
		let tools = dir.path().join("tools");
		std::fs::create_dir_all(&tools).unwrap();
		let identity = gh_identity("owner/repo", "1.2.3");
		let locks = locks(vec![gh_lock(identity.clone(), "v1.2.3").into()]);
		let requests = vec![gh_request(identity)];
		let report = report(&Catalog::new(LockTarget::X86_64LinuxGnu, &locks, &requests), &tools);
		assert_eq!(report.requested, vec![_status(&requests[0], InstallState::Missing, Some("v1.2.3"))]);
		assert!(report.unrequested.is_empty());
	}

	#[test]
	fn reports_unrequested_entries() {
		let dir = tempfile::tempdir().unwrap();
		let tools = dir.path().join("tools");
		let locked: LockedTool = gh_lock(gh_identity("owner/old", "9.0.0"), "v9.0.0").into();
		let report = report(&Catalog::new(LockTarget::X86_64LinuxGnu, &locks(vec![locked.clone()]), &[]), &tools);
		assert!(report.requested.is_empty());
		assert_eq!(report.unrequested, vec![locked]);
	}

	#[test]
	fn reports_duplicate_requests_per_config() {
		let dir = tempfile::tempdir().unwrap();
		let tools = dir.path().join("tools");
		std::fs::create_dir_all(tools.join("github_owner_repo/1.2.3")).unwrap();
		let identity = gh_identity("owner/repo", "1.2.3");
		let locks = locks(vec![gh_lock(identity.clone(), "v1.2.3").into()]);
		let mut system = gh_request(identity.clone());
		system.config_path = PathBuf::from("system/outpost.toml");
		let mut project = gh_request(identity);
		project.config_path = PathBuf::from("project/outpost.toml");
		let requests = vec![system, project];
		let report = report(&Catalog::new(LockTarget::X86_64LinuxGnu, &locks, &requests), &tools);
		assert_eq!(report.requested, vec![
			_status(&requests[0], InstallState::Installed, Some("v1.2.3")),
			_status(&requests[1], InstallState::Installed, Some("v1.2.3")),
		]);
	}

	#[test]
	fn reports_installed_requests_that_share_one_path() {
		let dir = tempfile::tempdir().unwrap();
		let tools = dir.path().join("tools");
		std::fs::create_dir_all(tools.join("github_owner_repo/1.0.0")).unwrap();
		let latest = gh_identity("owner/repo", "latest");
		let pinned = gh_identity("owner/repo", "1.0.0");
		let locks = locks(vec![gh_lock(latest.clone(), "v1.0.0").into(), gh_lock(pinned.clone(), "v1.0.0").into()]);
		let requests = vec![gh_request(latest), gh_request(pinned)];
		let report = report(&Catalog::new(LockTarget::X86_64LinuxGnu, &locks, &requests), &tools);
		assert_eq!(report.requested, vec![
			_status(&requests[0], InstallState::Installed, Some("v1.0.0")),
			_status(&requests[1], InstallState::Installed, Some("v1.0.0")),
		]);
		assert!(report.unrequested.is_empty());
	}
}
