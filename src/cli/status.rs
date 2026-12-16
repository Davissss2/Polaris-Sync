use anyhow::Result;
use clap::Parser;
use colored::Colorize;
use serde::Serialize;
use std::path::PathBuf;

use crate::{
	argon_info, argon_warn,
	cli::{client_util, Cli},
	config::Config,
	core::consent::Pending,
	ext::PathExt,
	luau_check::SyntaxIssue,
	project::{self, check_place_binding, Project},
	util,
};

/// Verify real Studio connection, placeId/gameId binding, pending prompts and sync health
#[derive(Parser)]
pub struct Status {
	/// Project path
	#[arg()]
	project: Option<PathBuf>,

	/// Project path (alias for positional `<PROJECT>`)
	#[arg(long = "project", value_name = "PATH", conflicts_with = "project")]
	project_flag: Option<PathBuf>,

	/// Session identifier
	#[arg(short = 's', long)]
	session: Option<String>,

	/// Server host name
	#[arg(short = 'H', long)]
	host: Option<String>,

	/// Server port
	#[arg(short = 'P', long)]
	port: Option<u16>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusReport {
	pub ok: bool,
	pub server_up: bool,
	pub daemon_running: bool,
	pub daemon_healthy: bool,
	pub studio_connected: bool,
	pub mode: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub place_id: Option<u64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub universe_id: Option<u64>,
	#[serde(default)]
	pub project_place_ids: Vec<u64>,
	pub place_id_mismatch: bool,
	pub out_of_sync_count: usize,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub address: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub project_name: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub project_path: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub active_project: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub active_project_path: Option<String>,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub multi_project: bool,
	#[serde(default, skip_serializing_if = "is_zero_usize")]
	pub route_count: usize,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub bound_game_id: Option<u64>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub bound_place_ids: Vec<u64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub studio_place_id: Option<u64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub studio_game_id: Option<u64>,
	pub place_match: String,
	pub studio_mode: String,
	pub team_create: bool,
	pub scripts_only: bool,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub live_only: bool,
	pub clients: Vec<String>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub workspace_clients: Vec<client_util::WorkspaceClientInfo>,
	pub pending_consent: Option<Pending>,
	pub unsynced_changes: usize,
	pub pending_playtest_changes: usize,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub validation_errors: Vec<SyntaxIssue>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub warnings: Vec<String>,
}

fn is_zero_usize(n: &usize) -> bool {
	*n == 0
}

impl Status {
	pub fn main(self) -> Result<()> {
		let project = self.project.or(self.project_flag);
		let report = collect_status(project, self.session, self.host, self.port)?;

		if Cli::json() {
			println!("{}", serde_json::to_string_pretty(&report)?);
			if !report.ok {
				std::process::exit(1);
			}
			return Ok(());
		}

		let project_label = report
			.active_project
			.as_deref()
			.or(report.project_name.as_deref())
			.unwrap_or("-");
		let ws_suffix = if report.multi_project {
			format!(" (workspace: {} projects)", report.route_count)
		} else {
			String::new()
		};

		argon_info!(
			"Project: {}{}\nDaemon: {} ({})\nStudio: {} (mode: {}, team create: {})\nPlace check: {} (project placeIds: {:?}, Studio placeId: {:?})",
			project_label.bold(),
			ws_suffix,
			if report.daemon_healthy { "healthy" } else if report.daemon_running { "unresponsive" } else { "stopped" },
			report.address.as_deref().unwrap_or("-"),
			if report.studio_connected {
				format!("connected ({})", report.clients.join(", "))
			} else {
				String::from("not connected")
			},
			report.studio_mode,
			if report.team_create { "yes" } else { "no" },
			report.place_match,
			report.bound_place_ids,
			report.studio_place_id,
		);

		for warning in &report.warnings {
			argon_warn!("{}", warning);
		}

		if report.workspace_clients.len() > 1 {
			let summary: Vec<String> = report
				.workspace_clients
				.iter()
				.map(|wc| {
					let pid = wc.place_id.map(|id| format!(" placeId={id}")).unwrap_or_default();
					format!("{} [{}]{}", wc.project, wc.clients.join(", "), pid)
				})
				.collect();
			argon_info!(
				"Workspace Studios ({}): {}",
				report.workspace_clients.len(),
				summary.join(" | ")
			);
		}

		if !report.ok {
			std::process::exit(1);
		}

		Ok(())
	}
}

pub fn collect_status(
	project_arg: Option<PathBuf>,
	session: Option<String>,
	host: Option<String>,
	port: Option<u16>,
) -> Result<StatusReport> {
	let project_path = project::resolve(project_arg.unwrap_or_default())
		.ok()
		.filter(|p| p.exists());
	let local_project = project_path.as_ref().and_then(|p| {
		Config::load_workspace(p.get_parent());
		Project::load(p).ok()
	});

	let mut warnings = Vec::new();
	let target = client_util::resolve_target(project_path.as_deref(), session, host, port).ok();

	let daemon_running = target
		.as_ref()
		.and_then(|t| t.pid)
		.map(util::process_exists)
		.unwrap_or(true);

	let daemon_status = target.as_ref().and_then(client_util::fetch_daemon_status);
	let daemon_healthy = daemon_status.is_some();

	if target.is_none() {
		warnings.push(String::from("No running Polaris daemon found for this project."));
	} else if !daemon_healthy {
		warnings.push(String::from(
			"Polaris daemon is registered but not responding on /status.",
		));
	}

	let bound_game_id = local_project
		.as_ref()
		.and_then(|p| p.game_id)
		.or_else(|| daemon_status.as_ref().and_then(|s| s.bound_game_id));

	let bound_place_ids = local_project
		.as_ref()
		.map(|p| p.place_ids.clone())
		.or_else(|| daemon_status.as_ref().map(|s| s.bound_place_ids.clone()))
		.unwrap_or_default();

	let studio_place_id = daemon_status.as_ref().and_then(|s| s.place_id);
	let studio_game_id = daemon_status.as_ref().and_then(|s| s.game_id);
	let clients = daemon_status.as_ref().map(|s| s.clients.clone()).unwrap_or_default();
	let studio_connected = !clients.is_empty();
	let pending_consent = daemon_status.as_ref().and_then(|s| s.pending.clone());
	let validation_errors = daemon_status
		.as_ref()
		.map(|s| s.validation_errors.clone())
		.unwrap_or_default();

	if daemon_healthy && !studio_connected {
		warnings.push(String::from(
			"Daemon is running, but no Roblox Studio editor is connected.",
		));
	}

	if let Some(ref pending) = pending_consent {
		warnings.push(format!(
			"Studio is waiting on a '{}' consent prompt. Clear it with `polaris consent --accept`.",
			pending.kind
		));
	}

	if !validation_errors.is_empty() {
		warnings.push(format!(
			"{} Luau syntax error(s) blocking sync. Run `polaris check` for details.",
			validation_errors.len()
		));
	}

	let live_only = daemon_status.as_ref().is_some_and(|s| s.live_only);

	let place_match = if live_only {
		String::from("live")
	} else if bound_game_id.is_none() && bound_place_ids.is_empty() {
		if studio_place_id.is_some() || studio_game_id.is_some() {
			warnings.push(String::from(
				"E_UNBOUND_PLACE: Project has neither gameId nor placeIds configured in default.project.json; push and auto-sync are blocked until you run `polaris bind --from-studio`.",
			));
		} else {
			warnings.push(String::from(
				"Project has neither gameId nor placeIds configured in default.project.json (any unpublished local place accepted).",
			));
		}
		String::from("unbound")
	} else if studio_place_id.is_none() && studio_game_id.is_none() {
		String::from("unknown")
	} else {
		match check_place_binding(bound_game_id, &bound_place_ids, studio_game_id, studio_place_id) {
			Ok(()) => String::from("matched"),
			Err(reason) => {
				warnings.push(reason);
				String::from("mismatch")
			}
		}
	};

	let ok = daemon_healthy
		&& studio_connected
		&& place_match != "mismatch"
		&& pending_consent.is_none()
		&& validation_errors.is_empty();

	let studio_mode = if studio_connected {
		daemon_status
			.as_ref()
			.map(|s| s.studio_mode.clone())
			.unwrap_or_else(|| String::from("unknown"))
	} else {
		String::from("unknown")
	};
	let mode = if !studio_connected {
		String::from("Unknown")
	} else {
		match studio_mode.as_str() {
			"edit" => String::from("Edit"),
			"play" => String::from("Play"),
			_ => String::from("Unknown"),
		}
	};
	let unsynced_changes = daemon_status.as_ref().map_or(0, |s| s.unsynced_changes);
	let pending_playtest_changes = daemon_status.as_ref().map_or(0, |s| s.pending_playtest_changes);
	let place_id_mismatch = place_match == "mismatch";

	let multi_project = daemon_status.as_ref().is_some_and(|s| s.multi_project);
	let route_count = daemon_status.as_ref().map_or(0, |s| s.route_count);
	let active_project = daemon_status
		.as_ref()
		.and_then(|s| {
			s.active_project
				.clone()
				.or_else(|| (!s.clients.is_empty() && !s.project_name.is_empty()).then(|| s.project_name.clone()))
		})
		.or_else(|| local_project.as_ref().map(|p| p.name.clone()));
	let active_project_path = daemon_status
		.as_ref()
		.and_then(|s| {
			s.active_project_path
				.clone()
				.or_else(|| (!s.clients.is_empty() && !s.project_path.is_empty()).then(|| s.project_path.clone()))
		})
		.or_else(|| project_path.as_ref().map(|p| p.to_string_lossy().to_string()));
	let resolved_project_name = local_project
		.as_ref()
		.map(|p| p.name.clone())
		.or_else(|| active_project.clone())
		.or_else(|| {
			(!multi_project)
				.then(|| {
					daemon_status
						.as_ref()
						.filter(|s| !s.project_name.is_empty())
						.map(|s| s.project_name.clone())
				})
				.flatten()
		});
	let resolved_project_path = project_path
		.map(|p| p.to_string_lossy().to_string())
		.or_else(|| active_project_path.clone())
		.or_else(|| {
			(!multi_project)
				.then(|| {
					daemon_status
						.as_ref()
						.filter(|s| !s.project_path.is_empty())
						.map(|s| s.project_path.clone())
				})
				.flatten()
		});

	Ok(StatusReport {
		ok,
		server_up: daemon_healthy,
		daemon_running: target.is_some() && daemon_running,
		daemon_healthy,
		studio_connected,
		mode,
		place_id: studio_place_id,
		universe_id: studio_game_id,
		project_place_ids: bound_place_ids.clone(),
		place_id_mismatch,
		out_of_sync_count: unsynced_changes,
		address: target.map(|t| t.address),
		project_name: resolved_project_name,
		project_path: resolved_project_path,
		active_project,
		active_project_path,
		multi_project,
		route_count,
		bound_game_id,
		bound_place_ids,
		studio_place_id,
		studio_game_id,
		place_match,
		studio_mode,
		team_create: daemon_status.as_ref().is_some_and(|s| s.team_create),
		scripts_only: daemon_status.as_ref().is_some_and(|s| s.scripts_only),
		live_only,
		clients,
		workspace_clients: daemon_status
			.as_ref()
			.map(|s| s.workspace_clients.clone())
			.unwrap_or_default(),
		pending_consent,
		unsynced_changes,
		pending_playtest_changes,
		validation_errors,
		warnings,
	})
}
