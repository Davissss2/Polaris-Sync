use env_logger::WriteStyle;
use log::{debug, error, info, warn};
#[cfg(feature = "profile")]
use puffin_http::Server;
#[cfg(feature = "profile")]
use std::mem::ManuallyDrop;
use std::{
	env,
	io::{self, IsTerminal},
	process::ExitCode,
};

#[allow(unused_imports)]
use polaris::{
	argon_error, argon_info, argon_warn, audit, client_util, config, constants, core, crash_handler, ext, glob,
	installer, integration, lock, logger, luau_check, middleware, plugin_target, program, project, resolution, server,
	sessions, studio, templates, util, vfs, workspace, Properties,
};

mod cli;

use cli::Cli;
use config::Config;

#[cfg(feature = "profile")]
const PROFILER_ADDRESS: &str = "localhost:8888";

fn main() -> ExitCode {
	crash_handler::hook();

	let config_kind = Config::load();
	let is_managed = installer::is_managed();

	let cli = Cli::new();

	let yes = cli.yes();
	let backtrace = cli.backtrace();
	let verbosity = cli.verbosity();
	let log_style = cli.log_style();

	if log_style == WriteStyle::Auto && io::stdin().is_terminal() {
		env::set_var("RUST_LOG_STYLE", "always");
	} else {
		env::set_var(
			"RUST_LOG_STYLE",
			match log_style {
				WriteStyle::Always => "always",
				_ => "never",
			},
		)
	}

	env::set_var("RUST_VERBOSE", verbosity.as_str());
	env::set_var("RUST_YES", if yes { "1" } else { "0" });
	env::set_var("RUST_BACKTRACE", if backtrace { "1" } else { "0" });

	logger::init(verbosity, log_style);

	match config_kind {
		Ok(kind) => info!("{kind:?} config loaded"),
		Err(err) => error!("Failed to load config file: {err}"),
	}

	// Installation is verified only after the CLI has been parsed,
	// so that commands like `--help` and `--version` stay side effect free
	match installer::verify(is_managed) {
		Ok(()) => info!("Polaris installation verified successfully!"),
		Err(err) => warn!("Failed to verify Polaris installation: {err}"),
	}

	// Non-blocking background self-updater (at most once per 12h for installed binaries,
	// SHA-256 verified against SHA256SUMS.txt, opt-out via POLARIS_NO_AUTO_UPDATE=1 or `polaris update --auto off`)
	cli::update::maybe_trigger_auto_update(cli.is_update_command(), cli.is_mcp_command(), Cli::json());

	if cfg!(debug_assertions) && cli.profile() {
		#[cfg(feature = "profile")]
		{
			match Server::new(PROFILER_ADDRESS) {
				Ok(server) => {
					let _ = ManuallyDrop::new(server);

					info!("Profiler started at {PROFILER_ADDRESS}");
				}
				Err(err) => {
					error!("Failed to start profiler: {err}");
				}
			}

			puffin::set_scopes_on(true);
		}
		#[cfg(not(feature = "profile"))]
		warn!("--profile requires building Polaris with `--features profile`");
	}

	match cli.main() {
		Ok(()) => {
			debug!("Successfully executed command!");
			ExitCode::SUCCESS
		}
		Err(err) => {
			argon_error!("{}", err);
			ExitCode::FAILURE
		}
	}
}
