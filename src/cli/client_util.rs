//! Shared HTTP & session resolution helpers for CLI commands (`status`, `push`,
//! `pull`, `diff`, `sync-file`, `exec`, `audit-assets`) and the MCP server.

use anyhow::{bail, Result};
use reqwest::{
	blocking::{Client, RequestBuilder},
	header::AUTHORIZATION,
};
use serde::Deserialize;
use std::{
	path::{Path, PathBuf},
	sync::OnceLock,
	time::Duration,
};

use crate::{core::consent::Pending, luau_check::SyntaxIssue, server, sessions, util};

#[derive(Debug, Clone)]
pub struct TargetSession {
	pub address: String,
	pub project_header: Option<String>,
	#[allow(dead_code)]
	pub session_id: Option<String>,
	pub pid: Option<u32>,
}

/// Resolves the target daemon URL from explicit `--host`/`--port`, session ID,
/// local project path, or falls back to the active session.
pub fn resolve_target(
	project_path: Option<&Path>,
	session: Option<String>,
	host: Option<String>,
	port: Option<u16>,
) -> Result<TargetSession> {
	let project_header = project_path.map(|p| p.to_string_lossy().to_string());

	if host.is_some() || port.is_some() {
		let h = host.clone().unwrap_or_else(|| String::from("localhost"));
		let p = port.unwrap_or(8000);
		return Ok(TargetSession {
			address: server::format_address(&h, p),
			project_header,
			session_id: session,
			pid: None,
		});
	}

	if let Some(ref sid) = session {
		if let Some(found) = sessions::get(Some(sid.clone()), None, None)? {
			if let Some(address) = found.get_address() {
				return Ok(TargetSession {
					address,
					project_header,
					session_id: Some(sid.clone()),
					pid: Some(found.pid),
				});
			}
		}
		bail!("No running session found with id '{sid}'");
	}

	if let Some(path) = project_path {
		let matches = sessions::find_all_for_project(path)?;
		if !matches.is_empty() {
			let mut best_healthy: Option<TargetSession> = None;
			let mut first_candidate: Option<TargetSession> = None;
			for (sid, found) in matches {
				let Some(address) = found.get_address() else {
					continue;
				};
				let candidate = TargetSession {
					address,
					project_header: project_header.clone(),
					session_id: Some(sid),
					pid: Some(found.pid),
				};
				if let Some(st) = fetch_daemon_status(&candidate) {
					if !st.clients.is_empty() {
						return Ok(candidate);
					}
					if best_healthy.is_none() {
						best_healthy = Some(candidate.clone());
					}
				}
				if first_candidate.is_none() {
					first_candidate = Some(candidate);
				}
			}
			if let Some(target) = best_healthy.or(first_candidate) {
				return Ok(target);
			}
		}
	}

	if let Some(found) = sessions::get(None, None, None)? {
		if let Some(address) = found.get_address() {
			return Ok(TargetSession {
				address,
				project_header,
				session_id: None,
				pid: Some(found.pid),
			});
		}
	}

	bail!("No running Polaris session found. Start one with `polaris serve`.")
}

static SHARED_HTTP_CLIENT: OnceLock<Client> = OnceLock::new();

/// Shared keep-alive HTTP client reused across CLI and MCP calls to avoid
/// rebuilding TLS/connection pools on every request.
pub fn shared_client() -> &'static Client {
	SHARED_HTTP_CLIENT.get_or_init(|| {
		Client::builder()
			.connect_timeout(Duration::from_secs(2))
			.pool_idle_timeout(Duration::from_secs(60))
			.build()
			.expect("failed to build shared HTTP client")
	})
}

pub fn http_client(timeout_ms: u64) -> Result<Client> {
	Ok(Client::builder()
		.connect_timeout(Duration::from_secs(2))
		.timeout(Duration::from_millis(timeout_ms))
		.build()?)
}

pub fn with_headers(req: RequestBuilder, target: &TargetSession) -> RequestBuilder {
	let mut req = req;
	if let Some(token) = util::read_token() {
		req = req.header(AUTHORIZATION, format!("Bearer {token}"));
	}
	if let Some(ref project) = target.project_header {
		req = req.header("X-Polaris-Project", project);
	}
	req
}

pub fn with_headers_timeout(req: RequestBuilder, target: &TargetSession, timeout_ms: u64) -> RequestBuilder {
	with_headers(req, target).timeout(Duration::from_millis(timeout_ms))
}

#[derive(Debug, Clone, serde::Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientRoleInfo {
	pub name: String,
	pub role: String,
}

#[derive(Debug, Clone, serde::Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceClientInfo {
	pub project: String,
	pub project_path: String,
	pub clients: Vec<String>,
	#[serde(default)]
	pub client_roles: Vec<ClientRoleInfo>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub place_id: Option<u64>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub game_id: Option<u64>,
	#[serde(default = "default_edit")]
	pub studio_mode: String,
	#[serde(default)]
	pub team_create: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub struct DaemonStatus {
	pub clients: Vec<String>,
	#[serde(default)]
	pub client_roles: Vec<ClientRoleInfo>,
	#[serde(default)]
	pub pending: Option<Pending>,
	#[serde(default)]
	pub place_id: Option<u64>,
	#[serde(default)]
	pub game_id: Option<u64>,
	#[serde(default = "default_edit")]
	pub studio_mode: String,
	#[serde(default)]
	pub team_create: bool,
	#[serde(default)]
	pub project_name: String,
	#[serde(default)]
	pub project_path: String,
	#[serde(default)]
	pub active_project: Option<String>,
	#[serde(default)]
	pub active_project_path: Option<String>,
	#[serde(default)]
	pub bound_game_id: Option<u64>,
	#[serde(default)]
	pub bound_place_ids: Vec<u64>,
	#[serde(default)]
	pub scripts_only: bool,
	#[serde(default)]
	pub live_only: bool,
	#[serde(default)]
	pub validate_luau: bool,
	#[serde(default)]
	pub unsynced_changes: usize,
	#[serde(default)]
	pub pending_playtest_changes: usize,
	#[serde(default)]
	pub validation_errors: Vec<SyntaxIssue>,
	#[serde(default)]
	pub client_relay_ready: bool,
	#[serde(default)]
	pub multi_project: bool,
	#[serde(default)]
	pub route_count: usize,
	#[serde(default)]
	pub workspace_clients: Vec<WorkspaceClientInfo>,
}

fn default_edit() -> String {
	String::from("edit")
}

pub fn fetch_daemon_status(target: &TargetSession) -> Option<DaemonStatus> {
	let client = shared_client();
	let resp = with_headers_timeout(client.get(format!("{}/status", target.address)), target, 1500)
		.send()
		.ok()?;
	if !resp.status().is_success() {
		return None;
	}
	resp.json::<DaemonStatus>().ok()
}

pub fn resolve_optional_project(project: Option<PathBuf>) -> Option<PathBuf> {
	let path = crate::project::resolve(project.unwrap_or_default()).ok()?;
	path.exists().then_some(path)
}
