use clap::Parser;
use clap::builder::styling::{AnsiColor, Style, Styles};

fn main() {
	let Args {} = Args::parse();
	outpost_migrate::migrate();
}

#[derive(Parser)]
#[command(version, about, long_about = None, styles = STYLES)]
struct Args {}

const HEADING: Style = AnsiColor::Yellow.on_default().bold();
const NAME: Style = AnsiColor::Cyan.on_default().bold();
const PLACEHOLDER: Style = AnsiColor::Cyan.on_default();
const STYLES: Styles = Styles::styled().header(HEADING).usage(HEADING).literal(NAME).placeholder(PLACEHOLDER);
