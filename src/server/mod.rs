use actix_msgpack::MsgPackConfig;
use actix_web::{
	http::header,
	web::{self, Data},
	App, HttpRequest, HttpResponse, HttpServer, Responder,
};
use derive_from_one::FromOne;
use rbx_dom_weak::types::Ref;
use serde::{Deserialize, Serialize};
use std::{io::Result, net::TcpListener, sync::Arc};

use crate::{
	constants::MAX_PAYLOAD_SIZE,
	core::{changes::Changes, snapshot::Snapshot, Core},
	project::ProjectDetails,
};

mod blob_store;
mod consent;
mod details;
mod exec;
mod home;
mod open;
mod read;
pub mod router;
mod snapshot;
mod status;
mod stop;
mod subscribe;
mod switch;
pub mod sync_ops;
mod unsubscribe;
mod write;

pub use router::Router;

#[derive(Debug, Clone, Serialize, FromOne)]
pub enum Message {
	SyncChanges(SyncChanges),
	SyncbackChanges(SyncbackChanges),
	SyncDetails(SyncDetails),
	ExecuteCode(ExecuteCode),
	Disconnect(Disconnect),
	DiffRequest(DiffRequest),
	PullRequest(PullRequest),
	PullInstanceRequest(PullInstanceRequest),
	PushInstanceRequest(PushInstanceRequest),
	SavePlaceRequest(SavePlaceRequest),
	InspectFileRequest(InspectFileRequest),
	SyncAckRequest(SyncAckRequest),
	CompileCheckRequest(CompileCheckRequest),
	VerifySyncRequest(VerifySyncRequest),
	SwitchServer(SwitchServer),
	TreeRequest(TreeRequest),
	InspectInstanceRequest(InspectInstanceRequest),
	GetLogsRequest(GetLogsRequest),
	SearchRequest(SearchRequest),
	SetPropsRequest(SetPropsRequest),
	DiagnoseRequest(DiagnoseRequest),
	SmokeProbeRequest(SmokeProbeRequest),
	ResolveAssetsRequest(ResolveAssetsRequest),
	InstallMeshRequest(InstallMeshRequest),
	RaycastAuditRequest(RaycastAuditRequest),
	AabbOverlapRequest(AabbOverlapRequest),
	ApplyLightingRequest(ApplyLightingRequest),
	TerrainSplineRequest(TerrainSplineRequest),
}

impl Message {
	pub fn is_change(&self) -> bool {
		matches!(self, Message::SyncChanges(_) | Message::SyncbackChanges(_))
	}
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncChanges(pub Changes);

#[derive(Debug, Clone, Serialize)]
pub struct SyncbackChanges();

#[derive(Debug, Clone, Serialize)]
pub struct SyncDetails(pub ProjectDetails);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecuteCode {
	pub code: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub request_id: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub mode: Option<String>,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub rollback: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Disconnect {
	pub message: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffRequest {
	pub request_id: String,
	pub scripts_only: bool,
	pub include_visual: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequest {
	pub request_id: String,
	pub scripts_only: bool,
	pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PullInstanceRequest {
	pub request_id: String,
	pub instance_path: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PushInstanceRequest {
	pub request_id: String,
	pub parent_path: String,
	pub replace: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub name_override: Option<String>,
	pub snapshot: Box<Snapshot>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SavePlaceRequest {
	pub request_id: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub notes: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InspectFileRequest {
	pub request_id: String,
	pub instance_id: Ref,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncAckRequest {
	pub request_id: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompileCheckScript {
	pub file: String,
	pub source: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompileCheckRequest {
	pub request_id: String,
	pub scripts: Vec<CompileCheckScript>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifySyncEntry {
	pub id: Ref,
	pub file: String,
	pub path: String,
	pub disk_hash: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifySyncRequest {
	pub request_id: String,
	pub scripts: Vec<VerifySyncEntry>,
	pub validate: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SwitchServer {
	pub host: String,
	pub port: u16,
	pub nonce: u64,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub place_ids: Vec<u64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub game_id: Option<u64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub place_name: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub from_port: Option<u16>,
	#[serde(default)]
	pub force: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TreeRequest {
	pub request_id: String,
	pub path: String,
	pub depth: usize,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub class_filter: Option<Vec<String>>,
	pub max_nodes: usize,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub max_children: Option<usize>,
	pub scripts_only: bool,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub bounds: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InspectInstanceRequest {
	pub request_id: String,
	pub path: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub paths: Option<Vec<String>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub properties: Option<Vec<String>>,
	pub include_source: bool,
	pub include_children: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub start_line: Option<usize>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub end_line: Option<usize>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub around_line: Option<usize>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub context_lines: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GetLogsRequest {
	pub request_id: String,
	pub level: String,
	pub limit: usize,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub contains: Option<String>,
	pub clear: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub since_ts: Option<u64>,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub include_history: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchRequest {
	pub request_id: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub query: Option<String>,
	pub path: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub class_filter: Option<Vec<String>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub tag: Option<String>,
	pub in_source: bool,
	pub case_sensitive: bool,
	pub max_results: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetPropsRequest {
	pub request_id: String,
	#[serde(skip_serializing_if = "String::is_empty")]
	pub path: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub properties: Option<serde_json::Map<String, serde_json::Value>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub attributes: Option<serde_json::Map<String, serde_json::Value>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub tags_add: Option<Vec<String>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub tags_remove: Option<Vec<String>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub ops: Option<Vec<serde_json::Value>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnoseRequest {
	pub request_id: String,
	pub scope: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub path: Option<String>,
	pub max_issues: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SmokeProbeRequest {
	pub request_id: String,
	pub void_y: f64,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub check_ui: bool,
	pub wait_character_sec: f64,
	pub collect_logs: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub since_ts: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolveAssetsRequest {
	pub request_id: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub path: Option<String>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub ids: Vec<u64>,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub fix: bool,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub check_all: bool,
	pub max_instances: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallMeshRequest {
	pub request_id: String,
	pub mesh_id: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub parent: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub name: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub position: Option<Vec<f64>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub rotation: Option<Vec<f64>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub size: Option<Vec<f64>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub scale: Option<f64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub anchored: Option<bool>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub can_collide: Option<bool>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub collision_fidelity: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub render_fidelity: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub surface_appearance_template: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub pbr: Option<serde_json::Value>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub placements: Option<Vec<serde_json::Value>>,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub replace: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub snap_to_ground: Option<bool>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub embed_depth: Option<f64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub max_slope_deg: Option<f64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub align_to_normal: Option<bool>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub ground_paths: Option<Vec<String>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub ignore_paths: Option<Vec<String>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub ignore_water: Option<bool>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub respect_can_collide: Option<bool>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub ray_start_y: Option<f64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub ray_length: Option<f64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub yield_every: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RaycastAuditRequest {
	pub request_id: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub path: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub min_x: Option<f64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub max_x: Option<f64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub min_z: Option<f64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub max_z: Option<f64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub start_y: Option<f64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub ray_length: Option<f64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub step: Option<f64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub max_samples: Option<usize>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub filter_path: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub ignore_paths: Option<Vec<String>>,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub ignore_water: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AabbOverlapRequest {
	pub request_id: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub path: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub mode: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub min_overlap: Option<f64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub max_pairs: Option<usize>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub ignore_names: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyLightingRequest {
	pub request_id: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub preset: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub lighting: Option<serde_json::Value>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub atmosphere: Option<serde_json::Value>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub bloom: Option<serde_json::Value>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub sun_rays: Option<serde_json::Value>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub color_correction: Option<serde_json::Value>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub sky: Option<serde_json::Value>,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub clear_existing_effects: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TerrainSplineRequest {
	pub request_id: String,
	pub kind: String,
	pub points: Vec<serde_json::Value>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub width: Option<f64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub depth: Option<f64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub bank_width: Option<f64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub bank_material: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub bed_material: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub material: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub border_material: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub border_width: Option<f64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub water_surface_offset: Option<f64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub water_color: Option<serde_json::Value>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub water_transparency: Option<f64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub water_wave_size: Option<f64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub water_wave_speed: Option<f64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub water_reflectance: Option<f64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub snap_to_terrain: Option<bool>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub flatten: Option<bool>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub clear_above: Option<f64>,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct AuthRequest {
	pub client_id: u32,
}

pub struct Server {
	router: Arc<Router>,
	host: String,
	port: u16,
	token: Option<String>,
}

impl Server {
	pub fn new(core: Arc<Core>, host: &str, port: u16, token: Option<String>) -> Self {
		Self {
			router: Arc::new(Router::single(core)),
			host: host.to_owned(),
			port,
			token,
		}
	}

	pub fn new_multi(cores: Vec<Arc<Core>>, host: &str, port: u16, token: Option<String>) -> Self {
		Self {
			router: Arc::new(Router::multi(cores)),
			host: host.to_owned(),
			port,
			token,
		}
	}

	pub fn new_multi_with_defaults(
		cores: Vec<Arc<Core>>,
		host: &str,
		port: u16,
		token: Option<String>,
		scripts_only: bool,
		validate_luau: bool,
		auto_accept: bool,
	) -> Self {
		Self {
			router: Arc::new(
				Router::multi(cores)
					.with_default_scripts_only(scripts_only)
					.with_default_validate_luau(validate_luau)
					.with_default_auto_accept(auto_accept),
			),
			host: host.to_owned(),
			port,
			token,
		}
	}

	pub fn new_workspace(
		cores: Vec<Arc<Core>>,
		workspace_dir: std::path::PathBuf,
		host: &str,
		port: u16,
		token: Option<String>,
	) -> Self {
		Self {
			router: Arc::new(Router::multi(cores).with_workspace_dir(workspace_dir)),
			host: host.to_owned(),
			port,
			token,
		}
	}

	#[allow(clippy::too_many_arguments)]
	pub fn new_workspace_with_defaults(
		cores: Vec<Arc<Core>>,
		workspace_dir: std::path::PathBuf,
		host: &str,
		port: u16,
		token: Option<String>,
		scripts_only: bool,
		validate_luau: bool,
		auto_accept: bool,
	) -> Self {
		Self {
			router: Arc::new(
				Router::multi(cores)
					.with_workspace_dir(workspace_dir)
					.with_default_scripts_only(scripts_only)
					.with_default_validate_luau(validate_luau)
					.with_default_auto_accept(auto_accept),
			),
			host: host.to_owned(),
			port,
			token,
		}
	}

	pub fn with_router_sync_defaults(self, watch: bool, initial_sync: &str, allow_initial_push: bool) -> Self {
		self.router.set_default_watch(watch);
		self.router
			.set_default_initial_sync(initial_sync.to_owned(), allow_initial_push);
		self
	}

	#[actix_web::main]
	pub async fn start(&self) -> Result<()> {
		let router = self.router.clone();
		let auth = Data::new(Auth::new(self.token.clone()));

		let mut server = HttpServer::new(move || {
			let mut msgpack_config = MsgPackConfig::default();
			msgpack_config.limit(MAX_PAYLOAD_SIZE);

			App::new()
				.app_data(Data::new(router.clone()))
				.app_data(auth.clone())
				.app_data(msgpack_config)
				.app_data(web::PayloadConfig::new(MAX_PAYLOAD_SIZE))
				.service(details::main)
				.service(status::main)
				.service(blob_store::upload_blob)
				.service(blob_store::download_blob)
				.service(blob_store::delete_blob)
				.service(router::list_routes)
				.service(router::register_route)
				.service(router::unregister_route)
				.service(router::reload_route)
				.service(router::rescan_workspace)
				.service(router::expect_playtest)
				.service(consent::announce)
				.service(consent::read_pending)
				.service(consent::decide)
				.service(consent::clear)
				.service(subscribe::main)
				.service(unsubscribe::main)
				.service(snapshot::main)
				.service(read::main)
				.service(write::main)
				.service(exec::main)
				.service(exec::result_json)
				.service(exec::result_msgpack)
				.service(sync_ops::push)
				.service(sync_ops::pull)
				.service(sync_ops::pull_instance)
				.service(sync_ops::push_instance)
				.service(sync_ops::save_place)
				.service(sync_ops::diff)
				.service(sync_ops::sync_file)
				.service(sync_ops::studio_sync_files)
				.service(sync_ops::rpc_result)
				.service(sync_ops::rpc_snapshot_result)
				.service(sync_ops::heartbeat)
				.service(sync_ops::studio_tree)
				.service(sync_ops::studio_inspect)
				.service(sync_ops::studio_logs)
				.service(sync_ops::ingest_playtest_logs)
				.service(sync_ops::studio_search)
				.service(sync_ops::studio_set_props)
				.service(sync_ops::studio_project_map)
				.service(sync_ops::studio_check)
				.service(sync_ops::studio_diagnose)
				.service(sync_ops::studio_smoke_probe)
				.service(sync_ops::studio_resolve_assets)
				.service(sync_ops::studio_install_mesh)
				.service(sync_ops::studio_raycast_audit)
				.service(sync_ops::studio_aabb_overlap)
				.service(sync_ops::studio_apply_lighting)
				.service(sync_ops::studio_terrain_river)
				.service(sync_ops::studio_terrain_path)
				.service(sync_ops::studio_batch)
				.service(open::main)
				.service(switch::main)
				.service(stop::main)
				.service(home::main)
				.default_service(web::to(Self::default_redirect))
		})
		.workers(2)
		.backlog(0)
		.disable_signals()
		.bind((self.host.clone(), self.port))?;

		// On Windows, Roblox Studio connecting to `localhost` may resolve ::1
		// (IPv6) even when the project config binds `127.0.0.1` (IPv4), and
		// vice versa. Always bind both loopback sockets when available.
		if self.host == "127.0.0.1" || self.host == "localhost" {
			if let Ok(v6) = TcpListener::bind(("::1", self.port)) {
				server = server.listen(v6)?;
			}
		}
		if self.host == "::1" || self.host == "localhost" {
			if let Ok(v4) = TcpListener::bind(("127.0.0.1", self.port)) {
				server = server.listen(v4)?;
			}
		}

		server.run().await
	}

	async fn default_redirect() -> impl Responder {
		web::Redirect::to("/")
	}
}

pub fn is_port_free(host: &str, port: u16) -> bool {
	TcpListener::bind((host, port)).is_ok()
}

/// Session token used to authenticate clients that can modify the project
#[derive(Clone, Debug)]
pub struct Auth {
	token: Option<String>,
}

impl Auth {
	pub fn new(token: Option<String>) -> Self {
		Self { token }
	}

	/// Whether a token is required. Without one, any local process can
	/// talk to the server, which is why `serve --secure` exists
	pub fn is_enabled(&self) -> bool {
		self.token.is_some()
	}

	pub fn check(&self, request: &HttpRequest) -> bool {
		let Some(expected) = &self.token else {
			return true;
		};

		request
			.headers()
			.get(header::AUTHORIZATION)
			.and_then(|value| value.to_str().ok())
			.map(|value| value.strip_prefix("Bearer ").unwrap_or(value))
			.is_some_and(|value| value == expected)
	}
}

/// Returns a `401` response when the request is not authorized
pub fn unauthorized(request: &HttpRequest, auth: &Auth) -> Option<HttpResponse> {
	if auth.check(request) {
		return None;
	}

	Some(HttpResponse::Unauthorized().body(
		"Missing or invalid session token. Copy the token printed by `polaris serve --secure` into the Polaris plugin settings",
	))
}

pub fn get_free_port(host: &str, port: u16) -> u16 {
	let mut port = port;

	if port == 0 {
		if let Ok(listener) = TcpListener::bind((host, 0)) {
			if let Ok(addr) = listener.local_addr() {
				return addr.port();
			}
		}
		port = 8000;
	}

	while !is_port_free(host, port) {
		port += 1;

		// This should never happen, but just in case
		if port == 65535 {
			break;
		}
	}

	port
}

pub fn format_address(host: &str, port: u16) -> String {
	format!("http://{host}:{port}")
}
