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
	installs: OnceCell<BTreeMap<PathBuf, Vec<InstallItem<'a>>>>,
}

impl<'a> Catalog<'a> {
	pub(crate) fn new(target: LockTarget, locks: &'a Locks, requests: &'a [ToolRequest]) -> Self {
		Self {
			target,
			locks,
			requests,
			requests_by_identity: OnceCell::new(),
			installs: OnceCell::new(),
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

	// several locked tools can point to the same install path
	pub(crate) fn installs(&self) -> &BTreeMap<PathBuf, Vec<InstallItem<'a>>> {
		self.installs.get_or_init(|| {
			let mut installs: BTreeMap<PathBuf, Vec<InstallItem<'a>>> = BTreeMap::new();
			for (lock_path, lock) in self.locks.iter() {
				for locked_tool in &lock.tools {
					let requests = self.requests_for(lock_path, locked_tool.identity()).to_vec();
					let items = installs.entry(locked_tool.install_path(self.target)).or_default();
					items.push(InstallItem { locked_tool, requests });
				}
			}
			installs
		})
	}
}

// a locked tool and the config requests that it pins
pub(crate) struct InstallItem<'a> {
	pub(crate) locked_tool: &'a LockedTool,
	pub(crate) requests: Vec<&'a ToolRequest>,
}

#[cfg(test)]
mod tests {
	use std::path::Path;

	use super::*;
	use crate::backend::_fixtures::{gh_identity, gh_lock, gh_request, locks};

	#[test]
	fn looks_up_requests_and_locked_tools_by_identity() {
		let identity = gh_identity("owner/repo", "1.0.0");
		let request = gh_request(identity.clone());
		let locks = locks(vec![gh_lock(identity, "v1.0.0").into()]);
		let catalog = Catalog::new(LockTarget::X86_64LinuxGnu, &locks, std::slice::from_ref(&request));
		assert_eq!(catalog.requests_for(&request.lock_path, request.tool.identity()).len(), 1);
		assert!(catalog.lock_for(&request.lock_path, request.tool.identity()).is_some());
		let missing = gh_request(gh_identity("owner/repo", "2.0.0"));
		assert!(catalog.requests_for(&missing.lock_path, missing.tool.identity()).is_empty());
		assert!(catalog.lock_for(&missing.lock_path, missing.tool.identity()).is_none());
	}

	#[test]
	fn groups_locked_tools_by_install_path() {
		let latest = gh_identity("owner/repo", "latest");
		let exact = gh_identity("owner/repo", "1.0.0");
		let other = gh_identity("owner/repo", "2.0.0");
		let locks = locks(vec![
			gh_lock(latest.clone(), "v1.0.0").into(),
			gh_lock(exact.clone(), "v1.0.0").into(),
			gh_lock(other, "v2.0.0").into(),
		]);
		let requests = [gh_request(latest), gh_request(exact)];
		let catalog = Catalog::new(LockTarget::X86_64LinuxGnu, &locks, &requests);
		let installs = catalog.installs();
		assert_eq!(installs.len(), 2);
		// tools locked to the same version share one install path
		let shared = installs.get(Path::new("github_owner_repo/1.0.0")).unwrap();
		assert_eq!(shared.len(), 2);
		assert!(shared.iter().all(|item| item.requests.len() == 1));
		// a locked tool is included even when no request matches it
		let separate = installs.get(Path::new("github_owner_repo/2.0.0")).unwrap();
		assert_eq!(separate.len(), 1);
		assert!(separate[0].requests.is_empty());
	}
}
