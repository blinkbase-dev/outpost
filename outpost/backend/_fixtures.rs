use std::collections::BTreeMap;
use std::fmt::Debug;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use reqwest::Client;
use tokio::fs;

use crate::config::loader::ConfigScope;
use crate::tools::lock::{GithubLock, Lock, LockedTool, Locks};
use crate::tools::tool_request::{GithubRequest, RequestedTool, ToolRequest};
use crate::tools::tool_spec::GithubIdentity;
use crate::tools::version::Version;

// tests run in parallel so each file gets a lock to keep a reader from seeing a partial write
static FILE_LOCKS: Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>> = Mutex::new(BTreeMap::new());

pub(crate) async fn read_or_record<F, Fut, E>(name: &str, fetch: F) -> String
where
	F: FnOnce() -> Fut,
	Fut: Future<Output = Result<String, E>>,
	E: Debug,
{
	let lock = Arc::clone(FILE_LOCKS.lock().unwrap().entry(name.to_owned()).or_default());
	let _guard = lock.lock().await;
	let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("backend/__fixtures").join(name);
	match fs::read_to_string(&file).await {
		Ok(body) => body,
		Err(_) => {
			let body = fetch().await.unwrap();
			fs::create_dir_all(file.parent().unwrap()).await.unwrap();
			fs::write(&file, &body).await.unwrap();
			body
		}
	}
}

pub(crate) fn http() -> Client {
	Client::builder().user_agent(concat!("outpost/", env!("CARGO_PKG_VERSION"))).build().unwrap()
}

#[allow(clippy::type_complexity)]
pub(crate) fn progress_events<T: Send + 'static>() -> (Arc<dyn Fn(T) + Send + Sync>, Arc<Mutex<Vec<T>>>) {
	let events = Arc::new(Mutex::new(Vec::new()));
	let progress: Arc<dyn Fn(T) + Send + Sync> = {
		let events = Arc::clone(&events);
		Arc::new(move |event| events.lock().unwrap().push(event))
	};
	(progress, events)
}

pub(crate) fn gh_identity(full_name: &str, version: &str) -> GithubIdentity {
	let (lane, version) = Version::parse_with_lane(version);
	GithubIdentity {
		api_url: String::new(),
		full_name: full_name.to_owned(),
		lane: lane.to_owned(),
		requested: version.unwrap(),
	}
}

pub(crate) fn gh_request(identity: GithubIdentity) -> ToolRequest {
	ToolRequest {
		config_path: PathBuf::from("outpost.toml"),
		scope: ConfigScope::Project,
		lock_path: PathBuf::from("outpost.lock"),
		env: Default::default(),
		tool: RequestedTool::Github(GithubRequest {
			identity,
			search_paths: vec![PathBuf::new()],
			exposed: None,
			rename_shims: None,
		}),
	}
}

pub(crate) fn gh_lock(identity: GithubIdentity, tag_name: &str) -> GithubLock {
	GithubLock {
		identity,
		tag_name: tag_name.to_owned(),
		assets: Vec::new(),
	}
}

impl From<GithubLock> for LockedTool {
	fn from(lock: GithubLock) -> Self {
		LockedTool::Github(lock)
	}
}

pub(crate) fn locks(tools: Vec<LockedTool>) -> Locks {
	Locks::new(BTreeMap::from([(PathBuf::from("outpost.lock"), Lock { version: 1, tools })]))
}
