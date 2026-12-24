use std::collections::BTreeMap;
use std::fmt::Debug;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use reqwest::Client;
use tokio::fs;

use super::_backend::ArchiveFormat;
use crate::config::loader::ConfigScope;
use crate::tools::lock::{AquaAsset, AquaLock, GithubLock, Lock, LockTarget, LockedTool, Locks};
use crate::tools::tool_request::{AquaRequest, GithubRequest, RequestedTool, ToolRequest};
use crate::tools::tool_spec::{AquaIdentity, GithubIdentity};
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

pub(crate) fn aqua_request(identity: AquaIdentity) -> ToolRequest {
	ToolRequest {
		config_path: PathBuf::from("outpost.toml"),
		scope: ConfigScope::Project,
		lock_path: PathBuf::from("outpost.lock"),
		env: Default::default(),
		tool: RequestedTool::Aqua(AquaRequest {
			identity,
			expose: None,
			rename_shims: None,
		}),
	}
}

pub(crate) fn aqua_lock(name: &str, files: &[(&str, &str)]) -> AquaLock {
	AquaLock {
		identity: AquaIdentity {
			name: name.to_owned(),
			vars: BTreeMap::new(),
			requested: Version::Latest,
		},
		version: "v1.0.0".to_owned(),
		assets: vec![AquaAsset {
			targets: vec![LockTarget::X86_64LinuxGnu],
			url: String::new(),
			size: None,
			format: ArchiveFormat::TarGz,
			integrity: String::new(),
			files: files.iter().map(|&(command, file)| (command.to_owned(), file.to_owned())).collect(),
		}],
	}
}

pub(crate) fn gh_identity(full_name: &str, version: &str) -> GithubIdentity {
	let (lane, version) = Version::parse_with_lane(version);
	GithubIdentity {
		api_url: None,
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
			expose: None,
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
