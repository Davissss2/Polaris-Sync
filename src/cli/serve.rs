use anyhow::{bail, Result};
use clap::{Parser, Subcommand, ValueEnum};
use colored::Colorize;
use log::{debug, info};
use std::{
	path::{Path, PathBuf},
	process,
	sync::Arc,
	thread,
	time::{Duration, Instant},
};

use crate::{
	argon_error, argon_info, argon_warn,
	cli::{client_util, stop, Cli},
	config::Config,
	core::Core,
	ext::PathExt,
	integration,
	program::{Program, ProgramName},
	project::{self, Project},
	server::{self, Server},
	sessions, util,
};

fn clean_abs_path(path: &Path) -> String {
	let abs = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
	let s = abs.to_string_lossy();
	#[cfg(target_os = "windows")]
	{
		s.strip_prefix(r"\\?\").unwrap_or(&s).to_owned()
	}
	#[cfg(not(target_os = "windows"))]
	{
		s.into_owned()
	}
}

#[derive(Subcommand)]
pub enum ServeSubcommand {
	/// Stop running `polaris serve` daemon(s) safely without touching `polaris mcp`
	Stop(ServeStop),
}

#[derive(Parser)]
pub struct ServeStop {
	/// Project path whose serve daemon should be stopped
	#[arg()]
	project: Option<PathBuf>,

	/// Session identifier
	#[arg(short = 's', long)]
	session: Option<String>,

	/// Server host name
	#[arg(short = 'H', long)]
	host: Option<String>,

	/// Server port
	#[arg(short = 'P', long)]
	port: Option<u16>,

	/// Stop all running `polaris serve` daemons (never touches `polaris mcp`)
	#[arg(short, long)]
	all: bool,
}

impl ServeStop {
	pub fn main(self) -> Result<()> {
		let mut stopped = Vec::new();
		let all_sessions = sessions::get_all()?;

		let targets: Vec<(String, sessions::Session)> = if self.all {
			all_sessions.into_iter().collect()
		} else if let Some(ref sid) = self.session {
			all_sessions.into_iter().filter(|(id, _)| id == sid).collect()
		} else if self.host.is_some() || self.port.is_some() {
			all_sessions
				.into_iter()
				.filter(|(_, s)| {
					let host_ok = self.host.is_none() || s.host == self.host;
					let port_ok = self.port.is_none() || s.port == self.port;
					host_ok && port_ok
				})
				.collect()
		} else if let Some(ref proj) = self.project {
			let resolved = project::resolve(proj.clone())?;
			all_sessions
				.into_iter()
				.filter(|(_, s)| s.serves_project(&resolved))
				.collect()
		} else if let Some(session) = sessions::get(None, None, None)? {
			all_sessions.into_iter().filter(|(_, s)| s == &session).collect()
		} else {
			Vec::new()
		};

		let mut stopped_pids = Vec::new();

		for (id, session) in targets {
			if stop::stop_session_safe(&session) {
				stopped_pids.push(session.pid);
				let _ = sessions::remove(&session);
				stopped.push(serde_json::json!({
					"id": id,
					"pid": session.pid,
					"address": session.get_address(),
					"project": session.project,
				}));
			}
		}

		// Sweep any orphaned serve PIDs recorded in polaris-serve.pid when stopping all
		// or when no sessions.toml entry matched. Never touches `polaris mcp`.
		if self.all || (stopped.is_empty() && self.session.is_none() && self.port.is_none() && self.project.is_none()) {
			for pid in sessions::read_serve_pids()? {
				if !stopped_pids.contains(&pid) && util::kill_serve_process(pid) {
					stopped_pids.push(pid);
					stopped.push(serde_json::json!({
						"id": serde_json::Value::Null,
						"pid": pid,
						"address": serde_json::Value::Null,
						"project": serde_json::Value::Null,
					}));
				}
			}
			if self.all {
				let _ = sessions::remove_all();
			}
		}

		let pid_file = sessions::serve_pid_file().ok().map(|p| p.to_string_lossy().to_string());

		if Cli::json() {
			println!(
				"{}",
				serde_json::to_string_pretty(&serde_json::json!({
					"ok": true,
					"stoppedCount": stopped.len(),
					"stopped": stopped,
					"pidFile": pid_file,
				}))?
			);
			return Ok(());
		}

		if stopped.is_empty() {
			argon_warn!("No matching `polaris serve` daemon found (MCP processes untouched)");
		} else {
			argon_info!(
				"Stopped {} `polaris serve` daemon(s) without touching `polaris mcp`",
				stopped.len().to_string().bold()
			);
		}

		Ok(())
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum InitialSyncMode {
	/// Hydrate tree IDs only on connect; NEVER overwrite Studio (default)
	#[value(alias = "studio-first")]
	None,
	/// Pull Studio state into disk on connect; NEVER overwrite Studio
	Pull,
	/// Allow pushing disk -> Studio on initial connect (requires explicit `--force-initial-push`)
	#[value(alias = "disk-first")]
	Push,
}

impl InitialSyncMode {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::None => "none",
			Self::Pull => "pull",
			Self::Push => "push",
		}
	}
}

/// Start local server and listen for file changes
#[derive(Parser)]
pub struct Serve {
	#[command(subcommand)]
	command: Option<ServeSubcommand>,

	/// Project path
	#[arg()]
	project: Option<PathBuf>,

	/// Session identifier
	#[arg()]
	session: Option<String>,

	/// Additional projects to serve on the same daemon (routed automatically by placeId/gameId)
	#[arg(long = "multi", value_name = "PROJECT", num_args = 1..)]
	multi: Vec<PathBuf>,

	/// Auto-discover and serve all `*/default.project.json` projects under a workspace folder on one fixed port
	#[arg(short = 'w', long = "workspace", value_name = "DIR")]
	workspace: Option<PathBuf>,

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

	/// Initial sync policy when Studio connects (default: none — never overwrites Studio)
	#[arg(long = "initial-sync", value_enum, default_value_t = InitialSyncMode::None)]
	initial_sync: InitialSyncMode,

	/// Alias for `--initial-sync none`: never push local files over Studio on connect
	#[arg(long = "no-initial-push", conflicts_with = "pull_first")]
	no_initial_push: bool,

	/// Alias for `--initial-sync pull`: pull Studio changes into disk on connect
	#[arg(long = "pull-first", conflicts_with = "no_initial_push")]
	pull_first: bool,

	/// Explicitly allow overwriting Studio on initial connect when using `--initial-sync push` (`-y` alone never enables this)
	#[arg(long = "force-initial-push")]
	force_initial_push: bool,

	/// Disable filesystem watcher auto-push; only explicit `push`, `ship`, and `sync-file` write to Studio
	#[arg(long = "no-watch", alias = "manual-sync")]
	no_watch: bool,

	/// Disable Luau syntax pre-validation before pushing script changes to Studio
	#[arg(long, alias = "no-check")]
	no_validate: bool,

	/// Run Polaris asynchronously
	#[arg(short = 'A', long = "async")]
	run_async: bool,

	/// Run Polaris as a real detached background daemon that survives subshell/terminal exit (Windows Job Object breakaway)
	#[arg(short = 'D', long = "daemon", alias = "detach")]
	daemon: bool,

	/// Require a session token from clients that can modify the project
	#[arg(long)]
	secure: bool,

	/// Do not automatically steer the Roblox Studio plugin to this server's port
	#[arg(long)]
	no_switch_plugin: bool,

	/// Run in live-only Studio bridge mode without requiring a local default.project.json
	#[arg(long)]
	live: bool,

	/// Spawn the Polaris child process (internal)
	#[arg(long, hide = true)]
	polaris_spawn: bool,
}

impl Serve {
	fn resolve_initial_sync(&self) -> Result<InitialSyncMode> {
		if self.no_initial_push {
			return Ok(InitialSyncMode::None);
		}
		if self.pull_first {
			return Ok(InitialSyncMode::Pull);
		}
		if self.initial_sync == InitialSyncMode::Push && !self.force_initial_push {
			bail!(
				"`--initial-sync push` requires explicit `--force-initial-push` to allow overwriting Roblox Studio on connect (`-y`/`--yes` never auto-approves initial Studio overwrite)."
			);
		}
		Ok(self.initial_sync)
	}

	pub fn main(self) -> Result<()> {
		if let Some(sub) = self.command {
			return match sub {
				ServeSubcommand::Stop(cmd) => cmd.main(),
			};
		}

		// Validate initial-sync / --force-initial-push upfront before spawning or binding
		let _ = self.resolve_initial_sync()?;

		if self.workspace.is_some() {
			return self.serve_workspace();
		}

		if !self.multi.is_empty() {
			return self.serve_multi();
		}

		if self.live {
			return self.serve_live();
		}

		let project_path = project::resolve(self.project.clone().unwrap_or_default())?;

		Config::load_workspace(project_path.get_parent());
		let config = Config::new();

		if !self.polaris_spawn && (self.daemon || self.run_async || config.run_async) {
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
		let initial_sync_mode = self.resolve_initial_sync()?.as_str();
		let watch = !self.no_watch;

		let core = Core::new_with_options(project, watch, scripts_only, validate_luau)?;
		core.set_initial_sync_mode(initial_sync_mode);
		core.consent().set_allow_initial_push(self.force_initial_push);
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

		let _ = sessions::save_last_daemon(&sessions::LastDaemonConfig {
			mode: String::from("project"),
			workspace: None,
			project: Some(PathBuf::from(clean_abs_path(&project_path))),
			multi: Vec::new(),
			scripts_only,
			host: Some(host.clone()),
			port: Some(port),
			no_validate: self.no_validate,
		});

		let token = resolve_token(self.secure)?;
		let (bind_place_ids, bind_game_id) = {
			let p = core.project();
			(p.place_ids.clone(), p.game_id)
		};
		let server = Server::new(core, &host, port, token);

		if !self.no_switch_plugin {
			if let Ok(target) = crate::plugin_target::write_target(&host, port, bind_place_ids, bind_game_id) {
				crate::plugin_target::notify_other_sessions_async(target);
			}
		}

		if Cli::json() {
			println!(
				"{}",
				serde_json::to_string(&serde_json::json!({
					"address": server::format_address(&host, port),
					"host": host,
					"port": port,
					"project": project_path.to_string_lossy(),
					"scriptsOnly": scripts_only,
					"watch": watch,
					"initialSyncMode": initial_sync_mode,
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

		if self.polaris_spawn {
			crate::program::detach_stdio_for_daemon();
		}

		server.start()?;

		Ok(())
	}

	fn serve_multi(self) -> Result<()> {
		let config = Config::new();

		if !self.polaris_spawn && (self.daemon || self.run_async || config.run_async) {
			return self.spawn();
		}

		let scripts_only = self.scripts_only || config.scripts_only;
		let validate_luau = !self.no_validate && config.validate_luau;
		let auto_accept = util::env_yes();
		let initial_sync_mode = self.resolve_initial_sync()?.as_str();
		let watch = !self.no_watch;
		let force_initial_push = self.force_initial_push;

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
			let proj_scripts_only = scripts_only || Config::project_scripts_only(&project.workspace_dir).unwrap_or(false);
			let core = Core::new_with_options(project, watch, proj_scripts_only, validate_luau)?;
			core.set_initial_sync_mode(initial_sync_mode);
			core.consent().set_allow_initial_push(force_initial_push);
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

		let _ = sessions::save_last_daemon(&sessions::LastDaemonConfig {
			mode: String::from("multi"),
			workspace: None,
			project: None,
			multi: resolved_paths
				.iter()
				.map(|p| PathBuf::from(clean_abs_path(p)))
				.collect(),
			scripts_only,
			host: Some(host.clone()),
			port: Some(port),
			no_validate: self.no_validate,
		});

		let token = resolve_token(self.secure)?;
		let server = Server::new_multi_with_defaults(cores, &host, port, token, scripts_only, validate_luau, auto_accept)
			.with_router_sync_defaults(watch, initial_sync_mode, force_initial_push);

		if !self.no_switch_plugin {
			if let Ok(target) = crate::plugin_target::write_target(&host, port, Vec::new(), None) {
				crate::plugin_target::notify_other_sessions_async(target);
			}
		}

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
					"watch": watch,
					"initialSyncMode": initial_sync_mode,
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

		if self.polaris_spawn {
			crate::program::detach_stdio_for_daemon();
		}

		server.start()?;
		Ok(())
	}

	fn serve_workspace(self) -> Result<()> {
		let config = Config::new();

		if !self.polaris_spawn && (self.daemon || self.run_async || config.run_async) {
			return self.spawn();
		}

		let ws_raw = self.workspace.clone().unwrap();
		let ws_dir = ws_raw.resolve()?;
		let discovered = crate::server::router::discover_workspace_projects(&ws_dir).map_err(|e| anyhow::anyhow!(e))?;

		if discovered.is_empty() {
			bail!(
				"No Roblox projects (`default.project.json` or `*.project.json`) found under {}",
				ws_dir.display().to_string().bold()
			);
		}

		let scripts_only = self.scripts_only || config.scripts_only;
		let validate_luau = !self.no_validate && config.validate_luau;
		let auto_accept = util::env_yes();
		let initial_sync_mode = self.resolve_initial_sync()?.as_str();
		let watch = !self.no_watch;
		let force_initial_push = self.force_initial_push;

		let mut resolved_paths = Vec::new();
		let mut cores = Vec::new();
		let mut skipped = Vec::new();

		for proj_path in discovered {
			match Project::load(&proj_path) {
				Ok(project) if project.is_place() => {
					let proj_scripts_only =
						scripts_only || Config::project_scripts_only(&project.workspace_dir).unwrap_or(false);
					match Core::new_with_options(project, watch, proj_scripts_only, validate_luau) {
						Ok(core) => {
							core.set_initial_sync_mode(initial_sync_mode);
							core.consent().set_allow_initial_push(force_initial_push);
							if auto_accept {
								core.consent().set_auto_accept(true);
							}
							resolved_paths.push(proj_path);
							cores.push(Arc::new(core));
						}
						Err(err) => {
							argon_warn!("Skipping {}: {}", proj_path.display(), err);
							skipped.push(proj_path.to_string_lossy().to_string());
						}
					}
				}
				Ok(_) => {
					skipped.push(proj_path.to_string_lossy().to_string());
				}
				Err(err) => {
					argon_warn!("Skipping {}: {}", proj_path.display(), err);
					skipped.push(proj_path.to_string_lossy().to_string());
				}
			}
		}

		if cores.is_empty() {
			bail!(
				"No valid place projects found under {}",
				ws_dir.display().to_string().bold()
			);
		}

		let host = self.host.unwrap_or_else(|| config.host.clone());
		let requested_port = self.port.unwrap_or(config.port);
		let port = resolve_port(&host, requested_port, config.scan_ports)?;

		let first_project = resolved_paths.first().cloned();
		sessions::add_with_projects(
			self.session.or_else(|| Some(String::from("workspace"))),
			Some(host.clone()),
			Some(port),
			process::id(),
			config.run_async,
			first_project,
			resolved_paths.clone(),
		)?;

		let _ = sessions::save_last_daemon(&sessions::LastDaemonConfig {
			mode: String::from("workspace"),
			workspace: Some(PathBuf::from(clean_abs_path(&ws_dir))),
			project: None,
			multi: Vec::new(),
			scripts_only,
			host: Some(host.clone()),
			port: Some(port),
			no_validate: self.no_validate,
		});

		let token = resolve_token(self.secure)?;
		let routes_summary: Vec<serde_json::Value> = cores
			.iter()
			.map(|c| {
				let p = c.project();
				serde_json::json!({
					"name": p.name,
					"project": p.path.to_string_lossy(),
					"placeIds": p.place_ids,
					"gameId": p.game_id,
				})
			})
			.collect();

		let server = Server::new_workspace_with_defaults(
			cores,
			ws_dir.clone(),
			&host,
			port,
			token,
			scripts_only,
			validate_luau,
			auto_accept,
		)
		.with_router_sync_defaults(watch, initial_sync_mode, force_initial_push);

		if !self.no_switch_plugin {
			if let Ok(target) = crate::plugin_target::write_target(&host, port, Vec::new(), None) {
				crate::plugin_target::notify_other_sessions_async(target);
			}
		}

		if Cli::json() {
			println!(
				"{}",
				serde_json::to_string(&serde_json::json!({
					"address": server::format_address(&host, port),
					"host": host,
					"port": port,
					"workspace": ws_dir.to_string_lossy(),
					"multiProject": true,
					"routeCount": resolved_paths.len(),
					"routes": routes_summary,
					"skipped": skipped,
					"scriptsOnly": scripts_only,
					"watch": watch,
					"initialSyncMode": initial_sync_mode,
					"validateLuau": validate_luau,
				}))?
			);
		} else {
			argon_info!(
				"Workspace daemon serving {} projects from {} on {} (auto-routed by placeId/gameId/name{})",
				resolved_paths.len().to_string().bold(),
				ws_dir.display().to_string().bold(),
				server::format_address(&host, port).bold(),
				if scripts_only { ", scripts-only" } else { "" }
			);
		}

		if self.polaris_spawn {
			crate::program::detach_stdio_for_daemon();
		}

		server.start()?;
		Ok(())
	}

	fn spawn(self) -> Result<()> {
		let effective_initial = self.resolve_initial_sync()?;
		let config = Config::new();
		let is_daemon = self.daemon;
		let host_for_probe = self.host.clone().unwrap_or_else(|| config.host.clone());
		let port_for_probe = self.port.unwrap_or(config.port);
		let ws_label = self.workspace.as_ref().map(|w| clean_abs_path(w));
		let scripts_only = self.scripts_only || config.scripts_only;
		let live = self.live;

		let mut args = vec![String::from("serve")];

		if let Some(project) = self.project {
			args.push(clean_abs_path(&project));
		}

		if let Some(session) = self.session {
			args.push(session);
		}

		if !self.multi.is_empty() {
			args.push("--multi".into());
			for m in self.multi {
				args.push(clean_abs_path(&m));
			}
		}

		if let Some(ref ws) = ws_label {
			args.push("--workspace".into());
			args.push(ws.clone());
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

		if effective_initial != InitialSyncMode::None {
			args.push("--initial-sync".into());
			args.push(effective_initial.as_str().into());
		}

		if self.force_initial_push {
			args.push("--force-initial-push".into());
		}

		if self.no_watch {
			args.push("--no-watch".into());
		}

		if self.no_validate {
			args.push("--no-validate".into());
		}

		if self.secure {
			args.push("--secure".into());
		}

		if self.no_switch_plugin {
			args.push("--no-switch-plugin".into());
		}

		if self.live {
			args.push("--live".into());
		}

		if is_daemon {
			args.push("-y".into());
		}

		// Program::spawn automatically appends `--polaris-spawn` and detaches from Windows Job Objects
		Program::new(ProgramName::Polaris).args(args).spawn()?;

		if is_daemon {
			let address = if port_for_probe > 0 {
				Some(server::format_address(&host_for_probe, port_for_probe))
			} else {
				None
			};

			let mut healthy = false;
			let mut pid: Option<u32> = None;
			let mut detected_address = address.clone();

			let deadline = Instant::now() + Duration::from_secs(5);
			while Instant::now() < deadline {
				if let Some(ref addr) = address {
					let probe = client_util::TargetSession {
						address: addr.clone(),
						project_header: None,
						session_id: None,
						pid: None,
					};
					if client_util::fetch_daemon_status(&probe).is_some() {
						healthy = true;
						if let Ok(Some((_, s))) = sessions::find_by_port(port_for_probe) {
							pid = Some(s.pid);
						}
						break;
					}
				} else if let Ok(all) = sessions::get_all() {
					if let Some((_, s)) = all.into_iter().find(|(_, s)| {
						util::process_exists(s.pid)
							&& s.get_address().is_some_and(|a| {
								client_util::fetch_daemon_status(&client_util::TargetSession {
									address: a,
									project_header: None,
									session_id: None,
									pid: Some(s.pid),
								})
								.is_some()
							})
					}) {
						healthy = true;
						pid = Some(s.pid);
						detected_address = s.get_address();
						break;
					}
				}
				thread::sleep(Duration::from_millis(120));
			}

			if Cli::json() {
				println!(
					"{}",
					serde_json::to_string(&serde_json::json!({
						"ok": healthy,
						"detached": true,
						"healthy": healthy,
						"pid": pid,
						"address": detected_address,
						"host": host_for_probe,
						"port": port_for_probe,
						"workspace": ws_label,
						"scriptsOnly": scripts_only,
						"liveOnly": live,
					}))?
				);
				use std::io::Write;
				let _ = std::io::stdout().flush();
				let _ = std::io::stderr().flush();
			} else if healthy {
				argon_info!(
					"Polaris daemon started detached on {} (PID {}{})",
					detected_address.as_deref().unwrap_or("-").bold(),
					pid.map_or_else(|| String::from("?"), |p| p.to_string()),
					if scripts_only { ", scripts-only" } else { "" }
				);
			} else {
				argon_warn!(
					"Polaris detached daemon spawned for {} but did not answer /status within 5s",
					detected_address.as_deref().unwrap_or("-")
				);
			}
		}

		Ok(())
	}

	fn serve_live(self) -> Result<()> {
		let config = Config::new();
		if !self.polaris_spawn && (self.daemon || self.run_async || config.run_async) {
			return self.spawn();
		}

		let core = Core::new_live()?;
		core.consent().set_auto_accept(true);
		let host = self.host.unwrap_or_else(|| config.host.clone());
		let requested_port = self.port.unwrap_or(config.port);
		let port = resolve_port(&host, requested_port, config.scan_ports)?;
		let core = Arc::new(core);

		sessions::add(
			self.session.or_else(|| Some(String::from("studio-live"))),
			Some(host.clone()),
			Some(port),
			process::id(),
			config.run_async,
			None,
		)?;

		let token = resolve_token(self.secure)?;
		let server = Server::new(core, &host, port, token);

		if !self.no_switch_plugin {
			if let Ok(target) = crate::plugin_target::write_target(&host, port, Vec::new(), None) {
				crate::plugin_target::notify_other_sessions_async(target);
			}
		}

		if Cli::json() {
			println!(
				"{}",
				serde_json::to_string(&serde_json::json!({
					"address": server::format_address(&host, port),
					"host": host,
					"port": port,
					"liveOnly": true,
				}))?
			);
		} else {
			argon_info!(
				"Serving Studio live-only bridge on: {} (no local project required)",
				server::format_address(&host, port).bold()
			);
		}

		if self.polaris_spawn {
			crate::program::detach_stdio_for_daemon();
		}

		server.start()?;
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

/// Spawns a detached `polaris serve` daemon for `project` (used by MCP `polaris_switch_project`).
pub fn spawn_detached_serve(
	project_path: &Path,
	host: Option<&str>,
	port: Option<u16>,
	scripts_only: bool,
	no_validate: bool,
	no_switch_plugin: bool,
) -> Result<()> {
	spawn_detached_serve_with_options(
		project_path,
		host,
		port,
		scripts_only,
		no_validate,
		no_switch_plugin,
		false,
	)
}

pub fn spawn_detached_serve_with_options(
	project_path: &Path,
	host: Option<&str>,
	port: Option<u16>,
	scripts_only: bool,
	no_validate: bool,
	no_switch_plugin: bool,
	no_watch: bool,
) -> Result<()> {
	let mut args = vec![
		String::from("serve"),
		project_path.to_string_lossy().to_string(),
		String::from("--no-initial-push"),
	];

	if let Some(host) = host {
		args.push("--host".into());
		args.push(host.to_owned());
	}

	if let Some(port) = port {
		args.push("--port".into());
		args.push(port.to_string());
	}

	if scripts_only {
		args.push("--scripts-only".into());
	}

	if no_watch {
		args.push("--no-watch".into());
	}

	if no_validate {
		args.push("--no-validate".into());
	}

	if no_switch_plugin {
		args.push("--no-switch-plugin".into());
	}

	args.push("-y".into());

	let _ = sessions::save_last_daemon(&sessions::LastDaemonConfig {
		mode: String::from("project"),
		workspace: None,
		project: Some(PathBuf::from(clean_abs_path(project_path))),
		multi: Vec::new(),
		scripts_only,
		host: host.map(str::to_owned),
		port,
		no_validate,
	});

	let mut prog = Program::new(ProgramName::Polaris);
	prog.current_dir(project_path.get_parent()).args(args).spawn()?;
	Ok(())
}

/// Spawns a detached `polaris serve --workspace <dir>` daemon (used by MCP autoStart).
#[allow(dead_code)]
pub fn spawn_detached_workspace(
	workspace_dir: &Path,
	host: Option<&str>,
	port: Option<u16>,
	scripts_only: bool,
	no_validate: bool,
	no_switch_plugin: bool,
) -> Result<()> {
	spawn_detached_workspace_with_options(
		workspace_dir,
		host,
		port,
		scripts_only,
		no_validate,
		no_switch_plugin,
		false,
	)
}

pub fn spawn_detached_workspace_with_options(
	workspace_dir: &Path,
	host: Option<&str>,
	port: Option<u16>,
	scripts_only: bool,
	no_validate: bool,
	no_switch_plugin: bool,
	no_watch: bool,
) -> Result<()> {
	let abs_ws = clean_abs_path(workspace_dir);
	let mut args = vec![
		String::from("serve"),
		String::from("--workspace"),
		abs_ws.clone(),
		String::from("--no-initial-push"),
	];

	if let Some(host) = host {
		args.push("--host".into());
		args.push(host.to_owned());
	}

	if let Some(port) = port {
		args.push("--port".into());
		args.push(port.to_string());
	}

	if scripts_only {
		args.push("--scripts-only".into());
	}

	if no_watch {
		args.push("--no-watch".into());
	}

	if no_validate {
		args.push("--no-validate".into());
	}

	if no_switch_plugin {
		args.push("--no-switch-plugin".into());
	}

	args.push("-y".into());

	let _ = sessions::save_last_daemon(&sessions::LastDaemonConfig {
		mode: String::from("workspace"),
		workspace: Some(PathBuf::from(&abs_ws)),
		project: None,
		multi: Vec::new(),
		scripts_only,
		host: host.map(str::to_owned),
		port,
		no_validate,
	});

	let mut prog = Program::new(ProgramName::Polaris);
	let work_dir = workspace_dir.parent().unwrap_or(workspace_dir);
	prog.current_dir(work_dir).args(args).spawn()?;
	Ok(())
}

/// Spawns a detached zero-config `polaris serve --live` Studio bridge daemon.
pub fn spawn_detached_live(host: Option<&str>, port: Option<u16>, no_switch_plugin: bool) -> Result<()> {
	let mut args = vec![String::from("serve"), String::from("--live")];

	if let Some(host) = host {
		args.push("--host".into());
		args.push(host.to_owned());
	}

	if let Some(port) = port {
		args.push("--port".into());
		args.push(port.to_string());
	}

	if no_switch_plugin {
		args.push("--no-switch-plugin".into());
	}

	args.push("-y".into());

	Program::new(ProgramName::Polaris).args(args).spawn()?;
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn serve_initial_sync_defaults_to_none_and_guards_push() {
		let default_ws = Serve::try_parse_from(["serve", "--workspace", "games"]).unwrap();
		assert_eq!(default_ws.resolve_initial_sync().unwrap(), InitialSyncMode::None);
		assert!(!default_ws.no_watch);

		let manual = Serve::try_parse_from(["serve", "--workspace", "games", "--no-initial-push", "--no-watch"]).unwrap();
		assert_eq!(manual.resolve_initial_sync().unwrap(), InitialSyncMode::None);
		assert!(manual.no_watch);

		let manual_alias = Serve::try_parse_from(["serve", "--workspace", "games", "--manual-sync", "--pull-first"]).unwrap();
		assert_eq!(manual_alias.resolve_initial_sync().unwrap(), InitialSyncMode::Pull);
		assert!(manual_alias.no_watch);

		// `--initial-sync push` MUST fail without `--force-initial-push`
		let unsafe_push = Serve::try_parse_from(["serve", "--workspace", "games", "--initial-sync", "push"]).unwrap();
		assert!(unsafe_push.resolve_initial_sync().is_err());

		let forced_push = Serve::try_parse_from([
			"serve",
			"--workspace",
			"games",
			"--initial-sync",
			"push",
			"--force-initial-push",
		])
		.unwrap();
		assert_eq!(forced_push.resolve_initial_sync().unwrap(), InitialSyncMode::Push);
	}
}
