mod backend;
mod config;
mod exec;
mod external;
mod install;
mod list;
mod shim;
mod tools;
mod ui;
mod upgrade;
mod which;

use clap::builder::styling::{AnsiColor, Style, Styles};
use clap::{Parser, Subcommand};
use indoc::formatdoc;

fn main() {
	let result = match Args::parse().command {
		Command::Install => install::install().map(|()| 0),
		Command::Upgrade(args) => upgrade::upgrade(args).map(|()| 0),
		Command::List => list::list().map(|()| 0),
		Command::Exec(args) => exec::exec(args),
		Command::Shim(args) => shim::shim(args).map(|()| 0),
		Command::Which(args) => which::which(args).map(|()| 0),
		Command::Migrate(args) => external::external("migrate", args),
	};
	match result {
		Ok(code) => std::process::exit(code),
		Err(error) => {
			eprintln!("{error}");
			std::process::exit(1);
		}
	}
}

#[derive(Parser)]
#[command(version, about, long_about = None, styles = STYLES, help_template = _help())]
struct Args {
	#[command(subcommand)]
	command: Command,
}

const HEADING: Style = AnsiColor::Yellow.on_default().bold();
const NAME: Style = AnsiColor::Cyan.on_default().bold();
const PLACEHOLDER: Style = AnsiColor::Cyan.on_default();
const STYLES: Styles = Styles::styled().header(HEADING).usage(HEADING).literal(NAME).placeholder(PLACEHOLDER);

fn _help() -> String {
	let tools = _commands(&["install", "upgrade", "list", "exec", "shim", "which"]);
	let database = _commands(&["migrate"]);
	formatdoc! {"
	{{usage-heading}} {{usage}}

	{HEADING}Tools:{HEADING:#}
	{tools}
	{HEADING}Database:{HEADING:#}
	{database}
	{HEADING}Options:{HEADING:#}
	{{options}}
	"}
}

// clap cannot group subcommands, so each group is rendered as the command list of its own command
fn _commands(names: &[&str]) -> String {
	let all = Command::augment_subcommands(clap::Command::default());
	let mut group = clap::Command::default()
		.styles(STYLES)
		.disable_help_subcommand(true)
		.help_template("{subcommands}");
	for name in names {
		group = group.subcommand(all.find_subcommand(name).expect("unknown command").clone());
	}
	group.render_help().ansi().to_string()
}

#[derive(Subcommand)]
enum Command {
	/// Install the tools requested by the config
	Install,
	/// Upgrade locked tools to newer versions
	Upgrade(upgrade::UpgradeArgs),
	/// List the tools
	List,
	/// Run a binary of a tool
	Exec(exec::ExecArgs),
	/// Generate the shims
	Shim(shim::ShimArgs),
	/// Show the path of a binary
	Which(which::WhichArgs),
	/// Run database migrations
	#[command(disable_help_flag = true)]
	Migrate(external::ExternalArgs),
}
