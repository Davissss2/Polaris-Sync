use anyhow::Result;
use clap::Parser;
use serde::{Deserialize, Serialize};
use std::{path::Path, time::Duration};

use crate::{argon_info, argon_warn, cli::Cli, core::consent::Pending, logger::Table, sessions, util};

/// List every Polaris session with its project and port
#[derive(Parser)]
pub struct List {
	/// Hide sessions whose process is no longer running
	#[arg(short, long)]
	alive: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionEntry {
	id: String,
	project: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	active_project: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	active_project_path: Option<String>,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	multi_project: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	route_count: Option<usize>,
	address: Option<String>,
	pid: u32,
	running: bool,
	healthy: bool,
	/// Editors attached to the session. None when the server is too old to
	/// answer, an empty list when nobody is listening
	clients: Option<Vec<String>>,
	/// All connected Studio projects/clients across a `--workspace` / `--multi` daemon
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	workspace_clients: Vec<crate::cli::client_util::WorkspaceClientInfo>,
	/// Confirmation the plugin is waiting on, if any
	pending: Option<Pending>,
	/// Place the attached editor is on, when the server can tell
	#[serde(skip_serializing_if = "Option::is_none")]
	place_id: Option<u64>,
}

impl List {
	pub fn main(self) -> Result<()> {
		let mut entries = sessions::get_all()?
			.into_iter()
			.map(|(id, session)| {
				let address = session.get_address();
				let running = util::process_exists(session.pid);
				let healthy = running && is_responsive(address.as_deref());
				let status = if healthy {
					fetch_status(address.as_deref())
				} else {
					None
				};

				let multi_project = status
					.as_ref()
					.map(|s| s.multi_project)
					.unwrap_or(session.projects.len() > 1);
				let route_count = status
					.as_ref()
					.filter(|s| s.route_count > 1)
					.map(|s| s.route_count)
					.or_else(|| (session.projects.len() > 1).then_some(session.projects.len()));
				let active_project = status.as_ref().and_then(|s| {
					s.active_project.clone().or_else(|| {
						(!s.clients.is_empty() && !s.project_name.is_empty()).then(|| s.project_name.clone())
					})
				});
				let active_project_path = status.as_ref().and_then(|s| {
					s.active_project_path.clone().or_else(|| {
						(!s.clients.is_empty() && !s.project_path.is_empty()).then(|| s.project_path.clone())
					})
				});
				let display_project_path = active_project_path.clone().or_else(|| {
					if multi_project {
						None
					} else {
						session.project.as_ref().map(|path| path.to_string_lossy().to_string())
					}
				});

				let workspace_clients = status.as_ref().map(|s| s.workspace_clients.clone()).unwrap_or_default();
				let all_clients: Option<Vec<String>> = if !workspace_clients.is_empty() {
					let merged: Vec<String> = workspace_clients
						.iter()
						.flat_map(|wc| wc.clients.iter().cloned())
						.collect();
					Some(merged)
				} else {
					status.as_ref().map(|status| status.clients.clone())
				};

				SessionEntry {
					healthy,
					clients: all_clients,
					workspace_clients,
					pending: status.as_ref().and_then(|status| status.pending.clone()),
					place_id: status.and_then(|status| status.place_id),
					id,
					project: display_project_path,
					active_project,
					active_project_path,
					multi_project,
					route_count,
					address,
					pid: session.pid,
					running,
				}
			})
			.filter(|entry| !self.alive || entry.running)
			.collect::<Vec<_>>();

		entries.sort_by(|a, b| a.id.cmp(&b.id));

		if Cli::json() {
			println!("{}", serde_json::to_string_pretty(&entries)?);

			return Ok(());
		}

		if entries.is_empty() {
			argon_warn!("There are no running sessions");

			return Ok(());
		}

		let mut table = Table::new();
		table.set_header(vec!["ID", "Project", "Address", "PID", "Status", "Clients", "Pending"]);

		for entry in entries {
			let project_label = format_entry_project(&entry);
			table.add_row(vec![
				entry.id,
				project_label,
				entry.address.unwrap_or_else(|| String::from("-")),
				entry.pid.to_string(),
				if entry.healthy {
					String::from("running")
				} else if entry.running {
					String::from("unresponsive")
				} else {
					String::from("stopped")
				},
				match entry.clients {
					Some(ref clients) if clients.is_empty() => String::from("none"),
					Some(ref clients) => clients.len().to_string(),
					None => String::from("-"),
				},
				match entry.pending {
					Some(ref pending) => pending.kind.clone(),
					None => String::from("-"),
				},
			]);
		}

		argon_info!("All Polaris sessions:\n\n{}", table);

		Ok(())
	}
}

fn format_entry_project(entry: &SessionEntry) -> String {
	if entry.workspace_clients.len() > 1 {
		let names: Vec<&str> = entry.workspace_clients.iter().map(|wc| wc.project.as_str()).collect();
		return format!("{} (workspace)", names.join(", "));
	}
	if let Some(ref active) = entry.active_project {
		if entry.multi_project {
			return format!("{active} (workspace)");
		}
		return active.clone();
	}
	if entry.multi_project {
		let count = entry.route_count.unwrap_or(0);
		if count > 0 {
			return format!("workspace ({count} projects)");
		}
		return String::from("workspace");
	}
	project_name(entry.project.as_deref())
}

fn project_name(path: Option<&str>) -> String {
	path.and_then(|path| Path::new(path).parent())
		.and_then(|path| path.file_name())
		.map(|name| name.to_string_lossy().to_string())
		.unwrap_or_else(|| String::from("-"))
}

/// Asks the server for its project details with a short timeout,
/// so a process that is alive but hung is not reported as healthy
fn is_responsive(address: Option<&str>) -> bool {
	let Some(address) = address else {
		return false;
	};

	let client = match reqwest::blocking::Client::builder()
		.timeout(Duration::from_millis(800))
		.build()
	{
		Ok(client) => client,
		Err(_) => return false,
	};

	client
		.get(format!("{address}/details"))
		.send()
		.is_ok_and(|response| response.status().is_success())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StatusResponse {
	clients: Vec<String>,
	/// Older servers do not send this field at all
	#[serde(default)]
	pending: Option<Pending>,
	/// Older servers do not send this field at all
	#[serde(default)]
	place_id: Option<u64>,
	#[serde(default)]
	project_name: String,
	#[serde(default)]
	project_path: String,
	#[serde(default)]
	active_project: Option<String>,
	#[serde(default)]
	active_project_path: Option<String>,
	#[serde(default)]
	multi_project: bool,
	#[serde(default)]
	route_count: usize,
	#[serde(default)]
	workspace_clients: Vec<crate::cli::client_util::WorkspaceClientInfo>,
}

/// Asks the session which editors are attached to it and what it is waiting on.
/// None means the server is too old to answer, which is not the same as nobody
/// being connected
fn fetch_status(address: Option<&str>) -> Option<StatusResponse> {
	let address = address?;

	let client = reqwest::blocking::Client::builder()
		.timeout(Duration::from_millis(800))
		.build()
		.ok()?;

	let response = client.get(format!("{address}/status")).send().ok()?;

	if !response.status().is_success() {
		return None;
	}

	response.json::<StatusResponse>().ok()
}
