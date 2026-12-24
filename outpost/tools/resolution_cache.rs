use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use reqwest::Url;
use serde::{Deserialize, Serialize};

use crate::backend::github;
use crate::config::toml::{empty_as_none, to_toml_string};
use crate::tools::lock::{GithubAsset, GithubLock, LockedTool};
use crate::tools::tool_spec::Identity;
use crate::tools::version::Version;

const CACHE_VERSION: u32 = 1;
const RESOLUTION_TTL: u64 = 24 * 60 * 60;

pub(crate) struct ResolutionCache {
	data_dir: PathBuf,
	github: HashMap<PathBuf, GithubCacheFile>,
	github_dirty: HashSet<PathBuf>,
}

impl ResolutionCache {
	pub(crate) fn load(data_dir: &Path, identities: &[Identity]) -> Self {
		let mut cache = Self {
			data_dir: data_dir.to_path_buf(),
			github: HashMap::new(),
			github_dirty: HashSet::new(),
		};
		let mut paths = HashSet::new();
		for identity in identities {
			match identity {
				Identity::Github(identity) => {
					let path = github::resolution_cache_path(data_dir, identity.api_url.as_ref(), &identity.full_name);
					if !paths.insert(path.clone()) {
						continue;
					}
					let Ok(text) = std::fs::read_to_string(&path) else {
						continue;
					};
					let Ok(file) = toml::from_str::<GithubCacheFile>(&text) else {
						continue;
					};
					if !_valid_github_file(&file, identity.api_url.as_ref(), &identity.full_name) {
						continue;
					}
					cache.github.insert(path, file);
				}
				// aqua, core, npm and pypi resolutions skip the cache
				Identity::Aqua(_) | Identity::Java(_) | Identity::Node(_) | Identity::Npm(_) | Identity::Python(_) | Identity::Pypi(_) | Identity::Rust(_) => {}
			}
		}
		cache
	}

	pub(crate) fn get(&self, identity: &Identity) -> Option<LockedTool> {
		match identity {
			Identity::Github(identity) => {
				let path = github::resolution_cache_path(&self.data_dir, identity.api_url.as_ref(), &identity.full_name);
				let file = self
					.github
					.get(&path)
					.filter(|file| _valid_github_file(file, identity.api_url.as_ref(), &identity.full_name))?;
				let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
				file
					.resolution
					.iter()
					.find(|entry| entry.lane == identity.lane && entry.requested == identity.requested && now.saturating_sub(entry.resolved_at) < RESOLUTION_TTL)
					.map(|entry| {
						LockedTool::Github(GithubLock {
							identity: identity.clone(),
							tag_name: entry.tag_name.clone(),
							assets: entry.assets.clone(),
						})
					})
			}
			Identity::Aqua(_) | Identity::Java(_) | Identity::Node(_) | Identity::Npm(_) | Identity::Python(_) | Identity::Pypi(_) | Identity::Rust(_) => None,
		}
	}

	#[expect(clippy::single_match, reason = "more backends will add arms")]
	pub(crate) fn put(&mut self, lock: &LockedTool) {
		match lock {
			LockedTool::Github(res) => {
				let identity = &res.identity;
				let path = github::resolution_cache_path(&self.data_dir, identity.api_url.as_ref(), &identity.full_name);
				let invalid = self
					.github
					.get(&path)
					.is_some_and(|file| !_valid_github_file(file, identity.api_url.as_ref(), &identity.full_name));
				if invalid {
					self.github.remove(&path);
				}
				let file = self.github.entry(path.clone()).or_insert_with(|| GithubCacheFile {
					version: CACHE_VERSION,
					backend: "github".to_owned(),
					api_url: identity.api_url.clone(),
					full_name: identity.full_name.clone(),
					resolution: Vec::new(),
				});
				let incoming = GithubResolutionRecord {
					lane: identity.lane.clone(),
					requested: identity.requested.clone(),
					resolved_at: SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(),
					tag_name: res.tag_name.clone(),
					assets: res.assets.clone(),
				};
				let existing = file
					.resolution
					.iter_mut()
					.find(|existing| existing.lane == incoming.lane && existing.requested == incoming.requested);
				if let Some(existing) = existing {
					*existing = incoming;
				} else {
					file.resolution.push(incoming);
				}
				self.github_dirty.insert(path);
			}
			_ => {}
		}
	}

	pub(crate) fn flush(&mut self) -> Result<(), ResolutionCacheError> {
		let mut paths: Vec<PathBuf> = self.github_dirty.iter().cloned().collect();
		paths.sort();
		for path in paths {
			let Some(file) = self.github.get(&path) else {
				return Err(ResolutionCacheError::MissingGithubFile(path.clone()));
			};
			if file.resolution.is_empty() {
				match std::fs::remove_file(&path) {
					Ok(()) => {}
					Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
					Err(error) => return Err(error.into()),
				}
			} else {
				let text = to_toml_string(file)?;
				std::fs::create_dir_all(path.parent().expect("resolution cache path has a parent"))?;
				let temp = path.with_extension("toml.tmp");
				let mut output = std::fs::File::create(&temp)?;
				output.write_all(text.as_bytes())?;
				output.sync_all()?;
				drop(output);
				std::fs::rename(&temp, &path)?;
			}
			self.github_dirty.remove(&path);
		}
		Ok(())
	}
}

fn _valid_github_file(file: &GithubCacheFile, api_url: Option<&Url>, full_name: &str) -> bool {
	file.version == CACHE_VERSION && file.backend == "github" && file.api_url.as_ref() == api_url && file.full_name == full_name
}

#[derive(Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct GithubCacheFile {
	version: u32,
	backend: String,
	#[serde(with = "empty_as_none")]
	api_url: Option<Url>,
	full_name: String,
	resolution: Vec<GithubResolutionRecord>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct GithubResolutionRecord {
	lane: String,
	requested: Version,
	resolved_at: u64,
	tag_name: String,
	#[serde(default, rename = "asset", skip_serializing_if = "Vec::is_empty")]
	assets: Vec<GithubAsset>,
}

#[derive(Debug)]
pub(crate) enum ResolutionCacheError {
	Io(std::io::Error),
	Serialize(toml_edit::ser::Error),
	MissingGithubFile(PathBuf),
}

impl From<std::io::Error> for ResolutionCacheError {
	fn from(error: std::io::Error) -> Self {
		Self::Io(error)
	}
}

impl From<toml_edit::ser::Error> for ResolutionCacheError {
	fn from(error: toml_edit::ser::Error) -> Self {
		Self::Serialize(error)
	}
}

impl fmt::Display for ResolutionCacheError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Io(error) => write!(f, "resolution cache io failed:\n{error}"),
			Self::Serialize(error) => write!(f, "resolution cache serialize failed:\n{error}"),
			Self::MissingGithubFile(path) => write!(f, "github cache file '{}' is dirty but missing from the cache", path.display()),
		}
	}
}

impl std::error::Error for ResolutionCacheError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		match self {
			Self::Io(error) => Some(error),
			Self::Serialize(error) => Some(error),
			Self::MissingGithubFile(_) => None,
		}
	}
}
