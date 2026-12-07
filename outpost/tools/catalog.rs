use std::cell::OnceCell;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use super::lock::{LockTarget, LockedTool, Locks};
use super::tool_request::ToolRequest;
use super::tool_spec::Identity;

// builds identity indexes for config requests on demand
pub(crate) struct Catalog<'a> {
	target: LockTarget,
	locks: &'a Locks,
	requests: &'a [ToolRequest],
	requests_by_identity: OnceCell<HashMap<(&'a PathBuf, Identity), Vec<&'a ToolRequest>>>,
	installations: OnceCell<Installations<'a>>,
}

impl<'a> Catalog<'a> {
	pub(crate) fn new(target: LockTarget, locks: &'a Locks, requests: &'a [ToolRequest]) -> Self {
		Self {
			target,
			locks,
			requests,
			requests_by_identity: OnceCell::new(),
			installations: OnceCell::new(),
		}
	}

	pub(crate) fn target(&self) -> LockTarget {
		self.target
	}

	pub(crate) fn locks(&self) -> &'a Locks {
		self.locks
	}

	pub(crate) fn requests(&self) -> &'a [ToolRequest] {
		self.requests
	}

	pub(crate) fn requests_for(&self, lock_path: &'a PathBuf, identity: Identity) -> &[&'a ToolRequest] {
		// every entry for an identity is kept so consumers own the precedence rule
		let index = self.requests_by_identity.get_or_init(|| {
			let mut index: HashMap<(&'a PathBuf, Identity), Vec<&'a ToolRequest>> = HashMap::with_capacity(self.requests.len());
			for request in self.requests {
				index.entry((&request.lock_path, request.tool.identity())).or_default().push(request);
			}
			index
		});
		index.get(&(lock_path, identity)).map_or(&[], Vec::as_slice)
	}

	// a request is pinned only by the entry in its own lock
	pub(crate) fn lock_for(&self, lock_path: &PathBuf, identity: Identity) -> Option<&'a LockedTool> {
		self.locks.tool(lock_path, &identity)
	}

	pub(crate) fn installations_by_path(&self) -> &Installations<'a> {
		self.installations.get_or_init(|| {
			let mut items_by_path: BTreeMap<PathBuf, Vec<InstallationItem<'a>>> = BTreeMap::new();
			for (path, lock) in self.locks.iter() {
				for tool in &lock.tools {
					// only requests pinned by this lock own its entry
					let requests = self.requests_for(path, tool.identity()).to_vec();
					items_by_path
						.entry(tool.install_path(self.target))
						.or_default()
						.push(InstallationItem { locked: tool, requests });
				}
			}
			items_by_path
		})
	}
}

pub(crate) type Installations<'a> = BTreeMap<PathBuf, Vec<InstallationItem<'a>>>;

pub(crate) struct InstallationItem<'a> {
	pub(crate) locked: &'a LockedTool,
	pub(crate) requests: Vec<&'a ToolRequest>,
}

#[cfg(test)]
mod tests {
	use std::path::{Path, PathBuf};

	use super::*;
	use crate::config::loader::ConfigScope;
	use crate::tools::lock::{GithubLock, Lock};
	use crate::tools::tool_request::{GithubRequest, RequestedTool};
	use crate::tools::tool_spec::GithubIdentity;
	use crate::tools::version::Version;

	fn _request(version: &str) -> ToolRequest {
		ToolRequest {
			config_path: PathBuf::from("outpost.toml"),
			scope: ConfigScope::Project,
			lock_path: PathBuf::from("outpost.lock"),
			tool: RequestedTool::Github(GithubRequest {
				identity: GithubIdentity {
					api_url: String::new(),
					full_name: "owner/repo".to_owned(),
					lane: String::new(),
					requested: Version::parse(version),
				},
				search_paths: vec![PathBuf::new()],
				exposed: None,
				rename_shims: None,
			}),
		}
	}

	fn _locks(tools: Vec<LockedTool>) -> Locks {
		Locks::new(BTreeMap::from([(PathBuf::from("outpost.lock"), Lock { version: 1, tools })]))
	}

	fn _locked(requested: &str, installed_version: &str) -> LockedTool {
		LockedTool::Github(GithubLock {
			identity: GithubIdentity {
				api_url: String::new(),
				full_name: "owner/repo".to_owned(),
				lane: String::new(),
				requested: Version::parse(requested),
			},
			tag_name: installed_version.to_owned(),
			assets: Vec::new(),
		})
	}

	#[test]
	fn looks_up_requests_and_lock_rows_by_identity() {
		let request = _request("1.0.0");
		let locks = _locks(vec![_locked("1.0.0", "v1.0.0")]);
		let catalog = Catalog::new(LockTarget::X86_64LinuxGnu, &locks, std::slice::from_ref(&request));
		assert_eq!(catalog.requests_for(&request.lock_path, request.tool.identity()).len(), 1);
		assert!(catalog.lock_for(&request.lock_path, request.tool.identity()).is_some());
		let missing = _request("2.0.0");
		assert!(catalog.requests_for(&missing.lock_path, missing.tool.identity()).is_empty());
		assert!(catalog.lock_for(&missing.lock_path, missing.tool.identity()).is_none());
	}

	#[test]
	fn groups_installation_items_by_install_path() {
		let locks = _locks(vec![_locked("latest", "v1.0.0"), _locked("1.0.0", "v1.0.0"), _locked("2.0.0", "v2.0.0")]);
		let requests = [_request("latest"), _request("1.0.0")];
		let catalog = Catalog::new(LockTarget::X86_64LinuxGnu, &locks, &requests);
		let installations = catalog.installations_by_path();
		assert_eq!(installations.len(), 2);
		let shared = installations.get(Path::new("github_owner_repo/1.0.0")).unwrap();
		assert_eq!(shared.len(), 2);
		let separate = installations.get(Path::new("github_owner_repo/2.0.0")).unwrap();
		assert_eq!(separate.len(), 1);
	}
}
