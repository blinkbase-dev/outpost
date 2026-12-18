use clap::Args;

use crate::config::{loader, locate, state};
use crate::tools::catalog::Catalog;
use crate::tools::lock::{self, LockTarget, Locks};
use crate::tools::{shims, tool_request};

type Error = Box<dyn std::error::Error + Send + Sync>;

pub(crate) fn shim(args: ShimArgs) -> Result<(), Error> {
	let cwd = std::env::current_dir()?;
	let paths = locate::locate(&cwd)?;
	let data_dir = paths.data_dir.as_deref().ok_or("no data directory")?;
	let tools_dir = paths.tools_dir.as_deref().ok_or("no tools directory")?;
	std::fs::create_dir_all(data_dir)?;
	let _guard = lock::acquire(data_dir)?;
	let (mut state, text) = state::read(data_dir)?;
	let configs = loader::load(&paths, &state.registered_paths)?;
	let requests = tool_request::requests(&configs)?;
	let locks = Locks::read(&configs)?;
	let catalog = Catalog::new(LockTarget::current()?, &locks, &requests);
	let pinned_installs = catalog.pinned_installs();
	shims::index_binaries_at(&mut state, tools_dir, pinned_installs, None, catalog.target())?;
	let index_err = shims::index_shims(&mut state, pinned_installs).err();
	state::write(data_dir, &state, text.as_deref())?;
	let shims_dir = paths.shims_dir.as_deref().ok_or("no shims directory")?;
	if args.force {
		shims::purge(shims_dir)?;
	}
	let generate_err = shims::generate(&state, shims_dir).err();
	// conflicts surface while indexing
	match index_err.or(generate_err) {
		Some(error) => Err(error.into()),
		None => Ok(()),
	}
}

#[derive(Args)]
pub(crate) struct ShimArgs {
	#[arg(long)]
	pub(crate) force: bool,
}
