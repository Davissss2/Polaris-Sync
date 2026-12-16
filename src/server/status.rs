use actix_web::{get, web::Data, HttpRequest, HttpResponse, Responder};
use serde::Serialize;
use std::sync::Arc;

use crate::{core::consent::Pending, luau_check::SyntaxIssue, server::Router};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ClientRoleInfo {
	name: String,
	role: String,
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
}

/// Reports which editors are attached to this session and full Studio state,
/// so `list`, `status`, MCP and editor extensions can tell "server up" from
/// "Studio actually connected to the matching place".
#[get("/status")]
async fn main(http_request: HttpRequest, router: Data<Arc<Router>>) -> impl Responder {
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
	let validate_luau = core.validate_luau();
	let unsynced_changes = queue.unsynced_count();
	let pending_playtest_changes = core.pending_playtest_changes();
	let validation_errors = core.validation_errors();

	let (project_name, project_path, bound_game_id, bound_place_ids) = {
		let p = core.project();
		(
			p.name.clone(),
			p.path.to_string_lossy().to_string(),
			p.game_id,
			p.place_ids.clone(),
		)
	};

	let route_count = router.list_routes().len();
	let multi_project = route_count > 1;
	let (active_project, active_project_path) = if !clients.is_empty() {
		(Some(project_name.clone()), Some(project_path.clone()))
	} else if let Some(connected) = router.connected_core() {
		let p = connected.project();
		(Some(p.name.clone()), Some(p.path.to_string_lossy().to_string()))
	} else if !multi_project {
		(Some(project_name.clone()), Some(project_path.clone()))
	} else {
		(None, None)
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
		live_only: core.live_only(),
		validate_luau,
		unsynced_changes,
		pending_playtest_changes,
		validation_errors,
		client_relay_ready,
		multi_project,
		route_count,
	})
}
