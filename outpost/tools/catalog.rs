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
	pinned_installs: OnceCell<PinnedInstalls<'a>>,
}

impl<'a> Catalog<'a> {
	pub(crate) fn new(target: LockTarget, locks: &'a Locks, requests: &'a [ToolRequest]) -> Self {
		Self {
			target,
			locks,
			requests,
			requests_by_identity: OnceCell::new(),
			pinned_installs: OnceCell::new(),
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

	pub(crate) fn pinned_installs(&self) -> &PinnedInstalls<'a> {
		self.pinned_installs.get_or_init(|| {
			let mut pinned_installs: PinnedInstalls<'a> = BTreeMap::new();
			for (path, lock) in self.locks.iter() {
				for tool in &lock.tools {
					let pinned = pinned_installs.entry(tool.install_path(self.target)).or_default();
					pinned.locks.push((path, tool));
					pinned.requests.extend(self.requests_for(path, tool.identity()));
				}
			}
			pinned_installs
		})
	}
}

pub(crate) type PinnedInstalls<'a> = BTreeMap<PathBuf, PinnedInstall<'a>>;

#[derive(Default)]
pub(crate) struct PinnedInstall<'a> {
	// each locked tool installed at this path and the lock file that holds it
	pub(crate) locks: Vec<(&'a PathBuf, &'a LockedTool)>,
	// config requests that these lock entries pin
	pub(crate) requests: Vec<&'a ToolRequest>,
}

#[cfg(test)]
mod tests {
	use std::path::Path;

	use super::*;
	use crate::backend::_fixtures::{gh_identity, gh_lock, gh_request, locks};

	#[test]
	fn looks_up_requests_and_lock_rows_by_identity() {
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
	fn groups_lock_entries_by_install_path() {
		let latest = gh_identity("owner/repo", "latest");
		let pinned = gh_identity("owner/repo", "1.0.0");
		let locks = locks(vec![
			gh_lock(latest.clone(), "v1.0.0").into(),
			gh_lock(pinned.clone(), "v1.0.0").into(),
			gh_lock(gh_identity("owner/repo", "2.0.0"), "v2.0.0").into(),
		]);
		let requests = [gh_request(latest), gh_request(pinned)];
		let catalog = Catalog::new(LockTarget::X86_64LinuxGnu, &locks, &requests);
		let pinned_installs = catalog.pinned_installs();
		assert_eq!(pinned_installs.len(), 2);
		let shared = pinned_installs.get(Path::new("github_owner_repo/1.0.0")).unwrap();
		assert_eq!(shared.locks.len(), 2);
		assert_eq!(shared.requests.len(), 2);
		let separate = pinned_installs.get(Path::new("github_owner_repo/2.0.0")).unwrap();
		assert_eq!(separate.locks.len(), 1);
		assert!(separate.requests.is_empty());
	}
}
