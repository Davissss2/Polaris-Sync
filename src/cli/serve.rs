use anyhow::{bail, Result};
use clap::Parser;
use colored::Colorize;
use log::{debug, info};
use std::{path::PathBuf, process, sync::Arc, thread};

use crate::{
	argon_error, argon_info, argon_warn,
	cli::Cli,
	config::Config,
	core::Core,
	ext::PathExt,
	integration,
	program::{Program, ProgramName},
	project::{self, Project},
	server::{self, Server},
	sessions, util,
};

/// Start local server and listen for file changes
#[derive(Parser)]
pub struct Serve {
	/// Project path
	#[arg()]
	project: Option<PathBuf>,

	/// Session identifier
	#[arg()]
	session: Option<String>,

	/// Additional projects to serve on the same daemon (routed automatically by placeId/gameId)
	#[arg(long = "multi", value_name = "PROJECT", num_args = 1..)]
	multi: Vec<PathBuf>,

	/// Server host name
	#[arg(short = 'H', long)]
	host: Option<String>,

	/// Server port (pass 0 to pick a free dynamic port)
	#[arg(short = 'P', long)]
	port: Option<u16>,

	/// Generate sourcemap every time files change
	#[arg(short, long)]
	sourcemap: bool,

	/// Whether to run using roblox-ts
	#[arg(short, long)]
	ts: bool,

	/// Sync only Luau scripts (never modify or delete Studio UI, MeshParts, or Audio)
	#[arg(long)]
	scripts_only: bool,

	/// Disable Luau syntax pre-validation before pushing script changes to Studio
	#[arg(long, alias = "no-check")]
	no_validate: bool,

	/// Run Polaris asynchronously
	#[arg(short = 'A', long = "async")]
	run_async: bool,

	/// Require a session token from clients that can modify the project
	#[arg(long)]
	secure: bool,

	/// Spawn the Polaris child process (internal)
	#[arg(long, hide = true)]
	polaris_spawn: bool,
}

impl Serve {
	pub fn main(self) -> Result<()> {
		if !self.multi.is_empty() {
			return self.serve_multi();
		}

		let project_path = project::resolve(self.project.clone().unwrap_or_default())?;

		Config::load_workspace(project_path.get_parent());
		let config = Config::new();

		if !self.polaris_spawn && (self.run_async || config.run_async) {
			return self.spawn();
		}

		let sourcemap_path = if self.sourcemap || config.with_sourcemap {
			Some(project_path.with_file_name("sourcemap.json"))
		} else {
			None
		};

		if !project_path.exists() {
			bail!(
				"No project files found in {}. Run {} to create new one",
				project_path.get_parent().to_string().bold(),
				"polaris init".bold(),
			);
		}

		let project = Project::load(&project_path)?;

		if !project.is_place() {
			bail!("Cannot serve non-place project!");
		}

		let use_wally = config.use_wally || (config.detect_project && project.is_wally());
		let use_ts = self.ts || config.ts_mode || (config.detect_project && project.is_ts());

		if use_wally {
			integration::check_wally_packages(&project.workspace_dir);
		}

		if use_ts {
			debug!("Starting roblox-ts");

			let working_dir = project_path.get_parent();

			let child = Program::new(ProgramName::Npx)
				.message("Failed to serve roblox-ts project")
				.current_dir(working_dir)
				.arg("rbxtsc")
				.arg("--watch")
				.spawn()?;

			if child.is_none() {
				return Ok(());
			}
		}

		let scripts_only = self.scripts_only || config.scripts_only;
		let validate_luau = !self.no_validate && config.validate_luau;

		let core = Core::new_with_options(project, true, scripts_only, validate_luau)?;
		if util::env_yes() {
			core.consent().set_auto_accept(true);
		}
		let host = self.host.unwrap_or(core.host().unwrap_or(config.host.clone()));
		let requested_port = self.port.unwrap_or(core.port().unwrap_or(config.port));
		let port = resolve_port(&host, requested_port, config.scan_ports)?;

		let core = Arc::new(core);

		if let Some(path) = sourcemap_path {
			let core = core.clone();
			let queue = core.queue();

			queue.subscribe_internal().unwrap();
			core.sourcemap(Some(path.clone()), false)?;

			argon_info!("Generated sourcemap at: {}", path.to_string().bold());

			thread::spawn(move || loop {
				let _message = queue.get_change(0).unwrap();

				info!("Regenerating sourcemap..");

				match core.sourcemap(Some(path.clone()), false) {
					Ok(()) => (),
					Err(err) => {
						argon_error!("Failed to regenerate sourcemap: {}", err);
					}
				}
			});
		}

		sessions::add(
			self.session,
			Some(host.clone()),
			Some(port),
			process::id(),
			config.run_async,
			Some(project_path.clone()),
		)?;

		let token = resolve_token(self.secure)?;
		let server = Server::new(core, &host, port, token);

		if Cli::json() {
			println!(
				"{}",
				serde_json::to_string(&serde_json::json!({
					"address": server::format_address(&host, port),
					"host": host,
					"port": port,
					"project": project_path.to_string_lossy(),
					"scriptsOnly": scripts_only,
					"validateLuau": validate_luau,
				}))?
			);
		} else {
			argon_info!(
				"Serving on: {}, project: {}{}",
				server::format_address(&host, port).bold(),
				project_path.to_string().bold(),
				if scripts_only { " (scripts-only)" } else { "" }
			);
		}

		server.start()?;

		Ok(())
	}

	fn serve_multi(self) -> Result<()> {
		let config = Config::new();

		if !self.polaris_spawn && (self.run_async || config.run_async) {
			return self.spawn();
		}

		let scripts_only = self.scripts_only || config.scripts_only;
		let validate_luau = !self.no_validate && config.validate_luau;
		let auto_accept = util::env_yes();

		let mut paths = Vec::new();
		if let Some(first) = self.project {
			paths.push(first);
		}
		paths.extend(self.multi);

		let mut resolved_paths = Vec::new();
		let mut cores = Vec::new();

		for raw in paths {
			let resolved = project::resolve(raw)?;
			if !resolved.exists() {
				bail!("Project file not found: {}", resolved.to_string().bold());
			}
			let project = Project::load(&resolved)?;
			if !project.is_place() {
				bail!("Cannot serve non-place project: {}", resolved.to_string().bold());
			}
			let core = Core::new_with_options(project, true, scripts_only, validate_luau)?;
			if auto_accept {
				core.consent().set_auto_accept(true);
			}
			resolved_paths.push(resolved);
			cores.push(Arc::new(core));
		}

		if cores.is_empty() {
			bail!("No projects provided to `--multi`");
		}

		let host = self.host.unwrap_or_else(|| config.host.clone());
		let requested_port = self.port.unwrap_or(config.port);
		let port = resolve_port(&host, requested_port, config.scan_ports)?;

		let first_project = resolved_paths.first().cloned();
		sessions::add_with_projects(
			self.session,
			Some(host.clone()),
			Some(port),
			process::id(),
			config.run_async,
			first_project,
			resolved_paths.clone(),
		)?;

		let token = resolve_token(self.secure)?;
		let server = Server::new_multi(cores, &host, port, token);

		if Cli::json() {
			println!(
				"{}",
				serde_json::to_string(&serde_json::json!({
					"address": server::format_address(&host, port),
					"host": host,
					"port": port,
					"multiProject": true,
					"projects": resolved_paths.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>(),
					"scriptsOnly": scripts_only,
					"validateLuau": validate_luau,
				}))?
			);
		} else {
			argon_info!(
				"Serving {} projects on {} (auto-routed by placeId/gameId)",
				resolved_paths.len().to_string().bold(),
				server::format_address(&host, port).bold()
			);
		}

		server.start()?;
		Ok(())
	}

	fn spawn(self) -> Result<()> {
		let mut args = vec![String::from("serve")];

		if let Some(project) = self.project {
			args.push(project.to_string());
		}

		if let Some(session) = self.session {
			args.push(session);
		}

		if !self.multi.is_empty() {
			args.push("--multi".into());
			for m in self.multi {
				args.push(m.to_string());
			}
		}

		if let Some(host) = self.host {
			args.push("--host".into());
			args.push(host)
		}

		if let Some(port) = self.port {
			args.push("--port".into());
			args.push(port.to_string());
		}

		if self.sourcemap {
			args.push("--sourcemap".into());
		}

		if self.ts {
			args.push("--ts".into());
		}

		if self.scripts_only {
			args.push("--scripts-only".into());
		}

		if self.no_validate {
			args.push("--no-validate".into());
		}

		if self.secure {
			args.push("--secure".into());
		}

		// Program::spawn automatically appends `--polaris-spawn`
		Program::new(ProgramName::Polaris).args(args).spawn()?;

		Ok(())
	}
}

fn resolve_port(host: &str, requested_port: u16, scan_ports: bool) -> Result<u16> {
	if requested_port == 0 {
		return Ok(server::get_free_port(host, 0));
	}

	if !server::is_port_free(host, requested_port) {
		if scan_ports {
			let new_port = server::get_free_port(host, requested_port);

			argon_warn!(
				"Port {} is already in use, using {} instead!",
				requested_port.to_string().bold(),
				new_port.to_string().bold()
			);

			Ok(new_port)
		} else {
			bail!(
				"Port {} is already in use! Enable {} setting or pass `--port 0` to pick a free port automatically",
				requested_port.to_string().bold(),
				"scan_ports".bold()
			);
		}
	} else {
		Ok(requested_port)
	}
}

fn resolve_token(secure: bool) -> Result<Option<String>> {
	if secure {
		let token = util::get_or_create_token()?;

		argon_info!(
			"Session token: {}. Paste it in the Polaris plugin settings",
			token.bold()
		);

		Ok(Some(token))
	} else {
		argon_warn!(
			"Session is open: any local process can control it. Run {} to require a token",
			"polaris serve --secure".bold()
		);

		Ok(None)
	}
}
