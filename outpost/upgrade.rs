use std::collections::HashSet;
use std::path::PathBuf;

use clap::Args;

use crate::config::loader::ConfigScope;
use crate::install::{BackendRequirements, InstallSession};
use crate::tools::tool_request::{self, ToolRequest};
use crate::tools::tool_spec::{Identity, ToolSpec};

type Error = Box<dyn std::error::Error + Send + Sync>;

pub(crate) fn upgrade(args: UpgradeArgs) -> Result<(), Error> {
	let mut session = InstallSession::start()?;
	let requests = tool_request::requests(&session.configs)?;
	let selected: Vec<&ToolRequest> = requests.iter().filter(|request| request.scope != ConfigScope::Registered).collect();
	// every tool is upgraded when none is named
	let mut upgrades = if args.tools.is_empty() { selected.clone() } else { Vec::new() };
	for name in &args.tools {
		// an npm scope also starts with @
		if name.strip_prefix("npm:@").unwrap_or(name).contains('@') {
			return Err(format!("'{name}' must not include a version, set it in the config instead").into());
		}
		let spec = ToolSpec::parse(name)?;
		let matches: Vec<&ToolRequest> = selected
			.iter()
			.copied()
			.filter(|request| spec.matches_loosely(&request.tool.identity()))
			.collect();
		if matches.is_empty() {
			return Err(format!("'{name}' is not requested by the current config").into());
		}
		upgrades.extend(matches);
	}
	let requested: HashSet<(&PathBuf, Identity)> = requests.iter().map(|request| (&request.lock_path, request.tool.identity())).collect();
	session.locks.retain(|path, tool| requested.contains(&(path, tool.identity())));
	let requirements = BackendRequirements::from(&selected);
	let required: Vec<&ToolRequest> = selected
		.iter()
		.flat_map(|request| requirements[&request.lock_path].required_by(request))
		.collect();
	let (first, rest): (Vec<&ToolRequest>, Vec<&ToolRequest>) = selected.into_iter().partition(|request| required.contains(request));
	session.resolve(&first, &upgrades)?;
	session.install(&requests, &first);
	let rest = session.locate_requirements(&requirements, rest);
	session.resolve(&rest, &upgrades)?;
	session.install(&requests, &rest);
	session.finish(&requests)
}

#[derive(Args)]
pub(crate) struct UpgradeArgs {
	tools: Vec<String>,
}
