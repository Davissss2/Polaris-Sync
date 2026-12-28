use actix_web::{get, web::Data, HttpRequest, HttpResponse, Responder};
use serde::Serialize;
use std::sync::Arc;

use crate::{
	core::{baseline::DriftedScript, consent::Pending},
	luau_check::SyntaxIssue,
	server::Router,
	util,
};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ClientRoleInfo {
	name: String,
	role: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceClientInfo {
	project: String,
	project_path: String,
	clients: Vec<String>,
	client_roles: Vec<ClientRoleInfo>,
	#[serde(skip_serializing_if = "Option::is_none")]
	place_id: Option<u64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	game_id: Option<u64>,
	studio_mode: String,
	team_create: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Status {
	clients: Vec<String>,
	client_roles: Vec<ClientRoleInfo>,
	/// Confirmation the plugin is waiting on, so `list` and `status` can explain
	/// why a session is not syncing instead of just showing an empty client list
	pending: Option<Pending>,
	/// Place the attached editor is on
	#[serde(skip_serializing_if = "Option::is_none")]
	place_id: Option<u64>,
	/// Game (Universe) the attached editor is on
	#[serde(skip_serializing_if = "Option::is_none")]
	game_id: Option<u64>,
	/// Current Studio mode (`edit` or `play`)
	studio_mode: String,
	/// Whether Studio reported Team Create active
	team_create: bool,
	/// Bound project metadata
	project_name: String,
	project_path: String,
	/// Active project actually resolved by connected Studio placeId/gameId (in workspace mode)
	#[serde(skip_serializing_if = "Option::is_none")]
	active_project: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	active_project_path: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	bound_game_id: Option<u64>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	bound_place_ids: Vec<u64>,
	scripts_only: bool,
	initial_sync_mode: String,
	has_baseline: bool,
	requires_initial_pull: bool,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	watcher_drift_blocks: Vec<DriftedScript>,
	#[serde(default)]
	live_only: bool,
	validate_luau: bool,
	unsynced_changes: usize,
	pending_playtest_changes: usize,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	validation_errors: Vec<SyntaxIssue>,
	/// Whether the Playtest Server's Client relay (RemoteFunction/RemoteEvent) is ready
	#[serde(default)]
	client_relay_ready: bool,
	multi_project: bool,
	route_count: usize,
	#[serde(skip_serializing_if = "Option::is_none")]
	workspace_dir: Option<String>,
	/// All connected Studio sessions across every mounted route in `--workspace` / `--multi` mode
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	workspace_clients: Vec<WorkspaceClientInfo>,
}

/// Reports which editors are attached to this session and full Studio state,
/// so `list`, `status`, MCP and editor extensions can tell "server up" from
/// "Studio actually connected to the matching place".
#[get("/status")]
pub async fn main(http_request: HttpRequest, router: Data<Arc<Router>>) -> impl Responder {
	let core = match router.resolve(&http_request, None, None, None) {
		Ok(core) => core,
		Err(err) => return HttpResponse::NotFound().body(err),
	};

	let queue = core.queue();
	let clients = queue.clients();
	let client_roles = queue
		.client_roles()
		.into_iter()
		.map(|(name, role)| ClientRoleInfo { name, role })
		.collect();
	let pending = core.consent().get();
	let place_id = core.place();
	let game_id = core.game_id();
	// Only report an active Studio mode while at least one Studio editor is attached
	let studio_mode = if clients.is_empty() {
		String::from("unknown")
	} else {
		core.studio_mode()
	};
	let team_create = !clients.is_empty() && core.team_create();
	let scripts_only = core.scripts_only();
	let initial_sync_mode = core.initial_sync_mode();
	let has_baseline = core.has_baseline();
	let requires_initial_pull =
		scripts_only && !has_baseline && initial_sync_mode != "push" && initial_sync_mode != "disk-first";
	let watcher_drift_blocks = core.watcher_drift_blocks();
	let validate_luau = core.validate_luau();
	let unsynced_changes = queue.unsynced_count();
	let pending_playtest_changes = core.pending_playtest_changes();
	let validation_errors = core.validation_errors();

	let (project_name, project_path, bound_game_id, bound_place_ids) = {
		let p = core.project();
		(
			p.name.clone(),
			util::strip_verbatim_prefix(&p.path).to_string_lossy().to_string(),
			p.game_id,
			p.place_ids.clone(),
		)
	};

	let route_count = router.list_routes().len();
	let workspace_dir = router
		.workspace_dir()
		.map(|d| util::strip_verbatim_prefix(&d).to_string_lossy().to_string());
	let multi_project = route_count > 1 || workspace_dir.is_some();
	let (active_project, active_project_path) = if !clients.is_empty() {
		(Some(project_name.clone()), Some(project_path.clone()))
	} else if let Some(connected) = router.connected_core() {
		let p = connected.project();
		(
			Some(p.name.clone()),
			Some(util::strip_verbatim_prefix(&p.path).to_string_lossy().to_string()),
		)
	} else if !multi_project {
		(Some(project_name.clone()), Some(project_path.clone()))
	} else {
		(None, None)
	};
	let workspace_clients: Vec<WorkspaceClientInfo> = if multi_project {
		router
			.all_cores()
			.into_iter()
			.filter_map(|route_core| {
				let rq = route_core.queue();
				let rclients = rq.clients();
				if rclients.is_empty() {
					return None;
				}
				let rroles = rq
					.client_roles()
					.into_iter()
					.map(|(name, role)| ClientRoleInfo { name, role })
					.collect();
				let p = route_core.project();
				Some(WorkspaceClientInfo {
					project: p.name.clone(),
					project_path: util::strip_verbatim_prefix(&p.path).to_string_lossy().to_string(),
					clients: rclients,
					client_roles: rroles,
					place_id: route_core.place(),
					game_id: route_core.game_id(),
					studio_mode: route_core.studio_mode(),
					team_create: route_core.team_create(),
				})
			})
			.collect()
	} else {
		Vec::new()
	};

	let client_relay_ready = !clients.is_empty() && queue.has_client_with_role("server") && core.client_relay_ready();

	HttpResponse::Ok().json(Status {
		clients,
		client_roles,
		pending,
		place_id,
		game_id,
		studio_mode,
		team_create,
		project_name,
		project_path,
		active_project,
		active_project_path,
		bound_game_id,
		bound_place_ids,
		scripts_only,
		initial_sync_mode,
		has_baseline,
		requires_initial_pull,
		watcher_drift_blocks,
		live_only: core.live_only(),
		validate_luau,
		unsynced_changes,
		pending_playtest_changes,
		validation_errors,
		client_relay_ready,
		multi_project,
		route_count,
		workspace_dir,
		workspace_clients,
	})
}
