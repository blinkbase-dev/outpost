use std::collections::BTreeMap;
use std::env::consts::EXE_SUFFIX;
use std::ffi::OsString;

use clap::Args;

use crate::tools::candidates;

type Error = Box<dyn std::error::Error + Send + Sync>;

pub(crate) fn external(name: &str, args: ExternalArgs) -> Result<i32, Error> {
	let path = std::env::current_exe()?.with_file_name(format!("op-{name}{EXE_SUFFIX}"));
	if !path.is_file() {
		return Err(format!("{} does not exist", path.display()).into());
	}
	Ok(candidates::run(&path, args.args, &BTreeMap::new(), None)?)
}

#[derive(Args)]
pub(crate) struct ExternalArgs {
	#[arg(trailing_var_arg = true, allow_hyphen_values = true)]
	args: Vec<OsString>,
}
