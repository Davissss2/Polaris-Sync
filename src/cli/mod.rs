use anyhow::Result;
use clap::{ColorChoice, Parser, Subcommand};
use clap_verbosity_flag::Verbosity;
use env_logger::fmt::WriteStyle;
use lazy_static::lazy_static;
use log::LevelFilter;
use std::{
	env,
	sync::atomic::{AtomicBool, Ordering},
};

use crate::util;

mod audit_assets;
mod bind;
mod bootstrap;
mod build;
mod check;
pub(crate) use polaris::client_util;
mod config;
mod consent;
mod debug;
mod diff;
mod doc;
mod exec;
mod import_rbxmx;
mod info;
mod init;
mod list;
mod mcp;
mod plugin;
mod pull;
mod pull_instance;
mod push;
mod push_instance;
mod resolve_assets;
mod save;
mod serve;
mod ship;
mod smoke_play;
mod snapshot;
mod sourcemap;
mod status;
mod stop;
mod studio;
mod switch_port;
mod sync_file;
mod toolchain;
mod tree;
pub mod update;
mod workspace;

lazy_static! {
	static ref OUTPUT_JSON: AtomicBool = AtomicBool::new(false);
}

macro_rules! about {
	() => {
		concat!("Polaris ", env!("CARGO_PKG_VERSION"))
	};
}

macro_rules! long_about {
	() => {
		concat!(
			"Polaris ",
			env!("CARGO_PKG_VERSION"),
			"\n",
			env!("CARGO_PKG_DESCRIPTION"),
			"\n",
			"Made with <3 by ",
			env!("CARGO_PKG_AUTHORS")
		)
	};
}

#[derive(Parser)]
#[clap(about = about!(), long_about = long_about!(), version)]
pub struct Cli {
	#[command(subcommand)]
	command: Commands,

	#[command(flatten)]
	verbose: Verbosity,

	/// Automatically answer to any prompts
	#[arg(short, long, global = true)]
	yes: bool,

	/// Print machine readable JSON instead of human output
	#[arg(long, global = true)]
	json: bool,

	/// Print full backtrace on panic
	#[arg(short = 'B', long, global = true)]
	backtrace: bool,

	#[arg(long, hide = true, global = true)]
	profile: bool,

	/// Output coloring: auto, always, never
	#[arg(
		long,
		short = 'C',
		global = true,
		value_name = "WHEN",
		default_value = "auto",
		hide_default_value = true,
		hide_possible_values = true
	)]
	pub color: ColorChoice,
}

impl Cli {
	pub fn new() -> Cli {
		let cli = Cli::parse();

		let json = cli.json || env::var("POLARIS_JSON").is_ok_and(|value| value == "1");

		OUTPUT_JSON.store(json, Ordering::Relaxed);

		cli
	}

	/// Whether commands should print machine readable JSON
	pub fn json() -> bool {
		OUTPUT_JSON.load(Ordering::Relaxed)
	}

	pub fn profile(&self) -> bool {
		self.profile
	}

	pub fn yes(&self) -> bool {
		if env::var("RUST_YES").is_ok() {
			return util::env_yes();
		}

		self.yes
	}

	pub fn backtrace(&self) -> bool {
		if env::var("RUST_BACKTRACE").is_ok() {
			return util::env_backtrace();
		}

		self.backtrace
	}

	pub fn verbosity(&self) -> LevelFilter {
		if env::var("RUST_VERBOSE").is_ok() {
			return util::env_verbosity();
		}

		self.verbose.log_level_filter()
	}

	pub fn log_style(&self) -> WriteStyle {
		if env::var("RUST_LOG_STYLE").is_ok() {
			return util::env_log_style();
		}

		match self.color {
			ColorChoice::Always => WriteStyle::Always,
			ColorChoice::Never => WriteStyle::Never,
			_ => WriteStyle::Auto,
		}
	}

	pub fn is_update_command(&self) -> bool {
		matches!(self.command, Commands::Update(_))
	}

	pub fn is_mcp_command(&self) -> bool {
		matches!(self.command, Commands::Mcp(_))
	}

	pub fn main(self) -> Result<()> {
		match self.command {
			Commands::Init(command) => command.main(),
			Commands::Serve(command) => command.main(),
			Commands::Build(command) => command.main(),
			Commands::Sourcemap(command) => command.main(),
			Commands::Stop(command) => command.main(),
			Commands::Studio(command) => command.main(),
			Commands::SwitchPort(command) => command.main(),
			Commands::Debug(command) => command.main(),
			Commands::Exec(command) => command.main(),
			Commands::Consent(command) => command.main(),
			Commands::List(command) => command.main(),
			Commands::Status(command) => command.main(),
			Commands::Push(command) => command.main(),
			Commands::Pull(command) => command.main(),
			Commands::PullInstance(command) => command.main(),
			Commands::PushInstance(command) => command.main(),
			Commands::ImportRbxmx(command) => command.main(),
			Commands::Save(command) => command.main(),
			Commands::SmokePlay(command) => command.main(),
			Commands::Diff(command) => command.main(),
			Commands::SyncFile(command) => command.main(),
			Commands::Tree(command) => command.main(),
			Commands::Check(command) => command.main(),
			Commands::AuditAssets(command) => command.main(),
			Commands::ResolveAssets(command) => command.main(),
			Commands::Mcp(command) => command.main(),
			Commands::Info(command) => command.main(),
			Commands::Plugin(command) => command.main(),
			Commands::Workspace(command) => command.main(),
			Commands::Config(command) => command.main(),
			Commands::Doc(command) => command.main(),
			Commands::Update(command) => command.main(),
			Commands::Bind(command) => command.main(),
			Commands::Bootstrap(command) => command.main(),
			Commands::Toolchain(command) => command.main(),
			Commands::Ship(command) => command.main(),
			Commands::Snapshot(command) => command.main(),
			Commands::Restore(command) => command.main(),
		}
	}
}

#[derive(Subcommand)]
pub enum Commands {
	Init(init::Init),
	Serve(serve::Serve),
	Bind(bind::Bind),
	Bootstrap(bootstrap::Bootstrap),
	Toolchain(toolchain::Toolchain),
	Ship(ship::Ship),
	Snapshot(snapshot::Snapshot),
	Restore(snapshot::RestoreArgs),
	Build(build::Build),
	Sourcemap(sourcemap::Sourcemap),
	Stop(stop::Stop),
	Studio(studio::Studio),
	SwitchPort(switch_port::SwitchPort),
	Debug(debug::Debug),
	Exec(exec::Exec),
	Consent(consent::Consent),
	List(list::List),
	Status(status::Status),
	Push(push::Push),
	Pull(pull::Pull),
	PullInstance(pull_instance::PullInstance),
	PushInstance(push_instance::PushInstance),
	ImportRbxmx(import_rbxmx::ImportRbxmx),
	Save(save::Save),
	SmokePlay(smoke_play::SmokePlay),
	Diff(diff::Diff),
	SyncFile(sync_file::SyncFile),
	Tree(tree::Tree),
	Check(check::Check),
	AuditAssets(audit_assets::AuditAssets),
	ResolveAssets(resolve_assets::ResolveAssets),
	Mcp(mcp::Mcp),
	Info(info::Info),
	Plugin(plugin::Plugin),
	Workspace(workspace::Workspace),
	Config(config::Config),
	Doc(doc::Doc),
	Update(update::Update),
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn cli_parses_serve_stop_and_push_mode() {
		assert!(Cli::try_parse_from(["polaris", "serve"]).is_ok());
		assert!(Cli::try_parse_from(["polaris", "serve", "."]).is_ok());
		assert!(Cli::try_parse_from(["polaris", "serve", "default.project.json", "--port", "8003"]).is_ok());
		assert!(Cli::try_parse_from(["polaris", "serve", "stop"]).is_ok());
		assert!(Cli::try_parse_from(["polaris", "serve", "stop", "--port", "8003"]).is_ok());
		assert!(Cli::try_parse_from(["polaris", "serve", "stop", "--all"]).is_ok());
		assert!(Cli::try_parse_from(["polaris", "push", "--mode", "edit"]).is_ok());
		assert!(Cli::try_parse_from(["polaris", "push", "--mode", "server"]).is_ok());
		assert!(Cli::try_parse_from(["polaris", "switch-port", "8003"]).is_ok());
		assert!(Cli::try_parse_from(["polaris", "set-port", "8003", "--host", "localhost", "--wait", "2"]).is_ok());
		assert!(Cli::try_parse_from(["polaris", "serve", "--port", "8003", "--no-switch-plugin"]).is_ok());
		assert!(Cli::try_parse_from(["polaris", "update"]).is_ok());
		assert!(Cli::try_parse_from(["polaris", "update", "--check", "--json"]).is_ok());
		assert!(Cli::try_parse_from(["polaris", "update", "--auto", "off"]).is_ok());
		assert!(Cli::try_parse_from(["polaris", "update", "--auto", "notify"]).is_ok());
		assert!(Cli::try_parse_from(["polaris", "update", "--version", "v0.2.0", "--no-plugin"]).is_ok());
		assert!(Cli::try_parse_from(["polaris", "self-update", "--check"]).is_ok());
	}
}
