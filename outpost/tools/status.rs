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
	use std::collections::BTreeMap;

	use super::*;
	use crate::config::loader::ConfigScope;
	use crate::tools::lock::{GithubLock, Lock, LockTarget, Locks};
	use crate::tools::tool_request::{GithubRequest, ToolRequest};
	use crate::tools::tool_spec::GithubIdentity;
	use crate::tools::version::Version;

	fn _locks(lock: Lock) -> Locks {
		Locks::new(BTreeMap::from([(PathBuf::from("outpost.lock"), lock)]))
	}

	#[test]
	fn reports_installed_and_missing_requests() {
		let dir = tempfile::tempdir().unwrap();
		let tools = dir.path().join("tools");
		std::fs::create_dir_all(tools.join("github_owner_repo/1.2.3")).unwrap();
		let lock = Lock {
			version: 1,
			tools: vec![LockedTool::Github(GithubLock {
				identity: GithubIdentity {
					api_url: String::new(),
					full_name: "owner/repo".to_owned(),
					lane: String::new(),
					requested: Version::parse("1.2.3"),
				},
				tag_name: "v1.2.3".to_owned(),
				assets: Vec::new(),
			})],
		};
		let requests = vec![
			ToolRequest {
				config_path: PathBuf::from("outpost.toml"),
				scope: ConfigScope::Project,
				lock_path: PathBuf::from("outpost.lock"),
				env: Default::default(),
				tool: RequestedTool::Github(GithubRequest {
					identity: GithubIdentity {
						api_url: String::new(),
						full_name: "owner/repo".to_owned(),
						lane: String::new(),
						requested: Version::parse("1.2.3"),
					},
					search_paths: vec![PathBuf::new()],
					exposed: None,
					rename_shims: None,
				}),
			},
			ToolRequest {
				config_path: PathBuf::from("outpost.toml"),
				scope: ConfigScope::Project,
				lock_path: PathBuf::from("outpost.lock"),
				env: Default::default(),
				tool: RequestedTool::Github(GithubRequest {
					identity: GithubIdentity {
						api_url: String::new(),
						full_name: "owner/other".to_owned(),
						lane: String::new(),
						requested: Version::parse("2.0.0"),
					},
					search_paths: vec![PathBuf::new()],
					exposed: None,
					rename_shims: None,
				}),
			},
		];
		let report = report(&Catalog::new(LockTarget::X86_64LinuxGnu, &_locks(lock), &requests), &tools);
		assert_eq!(report.requested, vec![
			ToolStatus {
				config_path: PathBuf::from("outpost.toml"),
				install_state: InstallState::Installed,
				version: Some("v1.2.3".to_owned()),
				tool: RequestedTool::Github(GithubRequest {
					identity: GithubIdentity {
						api_url: String::new(),
						full_name: "owner/repo".to_owned(),
						lane: String::new(),
						requested: Version::parse("1.2.3"),
					},
					search_paths: vec![PathBuf::new()],
					exposed: None,
					rename_shims: None,
				}),
			},
			ToolStatus {
				config_path: PathBuf::from("outpost.toml"),
				install_state: InstallState::Missing,
				version: None,
				tool: RequestedTool::Github(GithubRequest {
					identity: GithubIdentity {
						api_url: String::new(),
						full_name: "owner/other".to_owned(),
						lane: String::new(),
						requested: Version::parse("2.0.0"),
					},
					search_paths: vec![PathBuf::new()],
					exposed: None,
					rename_shims: None,
				}),
			},
		]);
		assert!(report.unrequested.is_empty());
	}

	#[test]
	fn reports_stale_lock_entry_with_tag() {
		let dir = tempfile::tempdir().unwrap();
		let tools = dir.path().join("tools");
		std::fs::create_dir_all(&tools).unwrap();
		let lock = Lock {
			version: 1,
			tools: vec![LockedTool::Github(GithubLock {
				identity: GithubIdentity {
					api_url: String::new(),
					full_name: "owner/repo".to_owned(),
					lane: String::new(),
					requested: Version::parse("1.2.3"),
				},
				tag_name: "v1.2.3".to_owned(),
				assets: Vec::new(),
			})],
		};
		let requests = vec![ToolRequest {
			config_path: PathBuf::from("outpost.toml"),
			scope: ConfigScope::Project,
			lock_path: PathBuf::from("outpost.lock"),
			env: Default::default(),
			tool: RequestedTool::Github(GithubRequest {
				identity: GithubIdentity {
					api_url: String::new(),
					full_name: "owner/repo".to_owned(),
					lane: String::new(),
					requested: Version::parse("1.2.3"),
				},
				search_paths: vec![PathBuf::new()],
				exposed: None,
				rename_shims: None,
			}),
		}];
		let report = report(&Catalog::new(LockTarget::X86_64LinuxGnu, &_locks(lock), &requests), &tools);
		assert_eq!(report.requested, vec![ToolStatus {
			config_path: PathBuf::from("outpost.toml"),
			install_state: InstallState::Missing,
			version: Some("v1.2.3".to_owned()),
			tool: RequestedTool::Github(GithubRequest {
				identity: GithubIdentity {
					api_url: String::new(),
					full_name: "owner/repo".to_owned(),
					lane: String::new(),
					requested: Version::parse("1.2.3"),
				},
				search_paths: vec![PathBuf::new()],
				exposed: None,
				rename_shims: None,
			}),
		}]);
		assert!(report.unrequested.is_empty());
	}

	#[test]
	fn reports_unrequested_entries() {
		let dir = tempfile::tempdir().unwrap();
		let tools = dir.path().join("tools");
		let lock = Lock {
			version: 1,
			tools: vec![LockedTool::Github(GithubLock {
				identity: GithubIdentity {
					api_url: String::new(),
					full_name: "owner/old".to_owned(),
					lane: String::new(),
					requested: Version::parse("9.0.0"),
				},
				tag_name: "v9.0.0".to_owned(),
				assets: Vec::new(),
			})],
		};
		let expected = lock.tools.clone();
		let report = report(&Catalog::new(LockTarget::X86_64LinuxGnu, &_locks(lock), &[]), &tools);
		assert!(report.requested.is_empty());
		assert_eq!(report.unrequested, expected);
	}

	#[test]
	fn reports_duplicate_requests_per_config() {
		let dir = tempfile::tempdir().unwrap();
		let tools = dir.path().join("tools");
		std::fs::create_dir_all(tools.join("github_owner_repo/1.2.3")).unwrap();
		let lock = Lock {
			version: 1,
			tools: vec![LockedTool::Github(GithubLock {
				identity: GithubIdentity {
					api_url: String::new(),
					full_name: "owner/repo".to_owned(),
					lane: String::new(),
					requested: Version::parse("1.2.3"),
				},
				tag_name: "v1.2.3".to_owned(),
				assets: Vec::new(),
			})],
		};
		let requests = vec![
			ToolRequest {
				config_path: PathBuf::from("system/outpost.toml"),
				scope: ConfigScope::Project,
				lock_path: PathBuf::from("outpost.lock"),
				env: Default::default(),
				tool: RequestedTool::Github(GithubRequest {
					identity: GithubIdentity {
						api_url: String::new(),
						full_name: "owner/repo".to_owned(),
						lane: String::new(),
						requested: Version::parse("1.2.3"),
					},
					search_paths: vec![PathBuf::new()],
					exposed: None,
					rename_shims: None,
				}),
			},
			ToolRequest {
				config_path: PathBuf::from("project/outpost.toml"),
				scope: ConfigScope::Project,
				lock_path: PathBuf::from("outpost.lock"),
				env: Default::default(),
				tool: RequestedTool::Github(GithubRequest {
					identity: GithubIdentity {
						api_url: String::new(),
						full_name: "owner/repo".to_owned(),
						lane: String::new(),
						requested: Version::parse("1.2.3"),
					},
					search_paths: vec![PathBuf::new()],
					exposed: None,
					rename_shims: None,
				}),
			},
		];
		let report = report(&Catalog::new(LockTarget::X86_64LinuxGnu, &_locks(lock), &requests), &tools);
		assert_eq!(report.requested, vec![
			ToolStatus {
				config_path: PathBuf::from("system/outpost.toml"),
				install_state: InstallState::Installed,
				version: Some("v1.2.3".to_owned()),
				tool: RequestedTool::Github(GithubRequest {
					identity: GithubIdentity {
						api_url: String::new(),
						full_name: "owner/repo".to_owned(),
						lane: String::new(),
						requested: Version::parse("1.2.3"),
					},
					search_paths: vec![PathBuf::new()],
					exposed: None,
					rename_shims: None,
				}),
			},
			ToolStatus {
				config_path: PathBuf::from("project/outpost.toml"),
				install_state: InstallState::Installed,
				version: Some("v1.2.3".to_owned()),
				tool: RequestedTool::Github(GithubRequest {
					identity: GithubIdentity {
						api_url: String::new(),
						full_name: "owner/repo".to_owned(),
						lane: String::new(),
						requested: Version::parse("1.2.3"),
					},
					search_paths: vec![PathBuf::new()],
					exposed: None,
					rename_shims: None,
				}),
			},
		]);
	}

	#[test]
	fn reports_installed_requests_that_share_one_path() {
		let dir = tempfile::tempdir().unwrap();
		let tools = dir.path().join("tools");
		std::fs::create_dir_all(tools.join("github_owner_repo/1.0.0")).unwrap();
		let lock = Lock {
			version: 1,
			tools: vec![
				LockedTool::Github(GithubLock {
					identity: GithubIdentity {
						api_url: String::new(),
						full_name: "owner/repo".to_owned(),
						lane: String::new(),
						requested: Version::parse("latest"),
					},
					tag_name: "v1.0.0".to_owned(),
					assets: Vec::new(),
				}),
				LockedTool::Github(GithubLock {
					identity: GithubIdentity {
						api_url: String::new(),
						full_name: "owner/repo".to_owned(),
						lane: String::new(),
						requested: Version::parse("1.0.0"),
					},
					tag_name: "v1.0.0".to_owned(),
					assets: Vec::new(),
				}),
			],
		};
		let requests = vec![
			ToolRequest {
				config_path: PathBuf::from("outpost.toml"),
				scope: ConfigScope::Project,
				lock_path: PathBuf::from("outpost.lock"),
				env: Default::default(),
				tool: RequestedTool::Github(GithubRequest {
					identity: GithubIdentity {
						api_url: String::new(),
						full_name: "owner/repo".to_owned(),
						lane: String::new(),
						requested: Version::parse("latest"),
					},
					search_paths: vec![PathBuf::new()],
					exposed: None,
					rename_shims: None,
				}),
			},
			ToolRequest {
				config_path: PathBuf::from("outpost.toml"),
				scope: ConfigScope::Project,
				lock_path: PathBuf::from("outpost.lock"),
				env: Default::default(),
				tool: RequestedTool::Github(GithubRequest {
					identity: GithubIdentity {
						api_url: String::new(),
						full_name: "owner/repo".to_owned(),
						lane: String::new(),
						requested: Version::parse("1.0.0"),
					},
					search_paths: vec![PathBuf::new()],
					exposed: None,
					rename_shims: None,
				}),
			},
		];
		let report = report(&Catalog::new(LockTarget::X86_64LinuxGnu, &_locks(lock), &requests), &tools);
		assert_eq!(report.requested.len(), 2);
		for status in &report.requested {
			assert_eq!(status.install_state, InstallState::Installed);
			assert_eq!(status.version.as_deref(), Some("v1.0.0"));
		}
		assert!(report.unrequested.is_empty());
	}
}
