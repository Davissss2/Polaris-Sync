//! Multi-project router hosted on a single Polaris HTTP daemon.
//!
//! Solves port-8000 collisions in monorepos: one daemon can serve multiple
//! `*.project.json` workspaces and automatically route Studio clients by their
//! `placeId`/`gameId`, and CLI/MCP requests by project path, name, or placeId.

use actix_web::{delete, get, post, web, HttpRequest, HttpResponse, Responder};
use serde::{Deserialize, Serialize};
use std::{
	collections::HashMap,
	path::{Path, PathBuf},
	sync::{Arc, RwLock},
};

use crate::{
	core::Core,
	project::{self, Project},
	server::{self, Auth},
};

#[derive(Clone)]
pub struct RouteEntry {
	pub key: String,
	pub project_path: PathBuf,
	pub core: Arc<Core>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteInfo {
	pub key: String,
	pub name: String,
	pub project: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub game_id: Option<u64>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub place_ids: Vec<u64>,
	pub clients: Vec<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub connected_place_id: Option<u64>,
	pub scripts_only: bool,
}

pub struct Router {
	routes: RwLock<Vec<RouteEntry>>,
	client_routes: RwLock<HashMap<u32, String>>,
}

impl Router {
	pub fn single(core: Arc<Core>) -> Self {
		let project_path = core.project().path.clone();
		let key = route_key(&project_path);

		Self {
			routes: RwLock::new(vec![RouteEntry {
				key,
				project_path,
				core,
			}]),
			client_routes: RwLock::new(HashMap::new()),
		}
	}

	pub fn multi(cores: Vec<Arc<Core>>) -> Self {
		let entries = cores
			.into_iter()
			.map(|core| {
				let project_path = core.project().path.clone();
				let key = route_key(&project_path);
				RouteEntry {
					key,
					project_path,
					core,
				}
			})
			.collect();

		Self {
			routes: RwLock::new(entries),
			client_routes: RwLock::new(HashMap::new()),
		}
	}

	pub fn is_multi(&self) -> bool {
		self.routes.read().unwrap().len() > 1
	}

	pub fn default_core(&self) -> Option<Arc<Core>> {
		self.routes.read().unwrap().first().map(|r| r.core.clone())
	}

	pub fn all_cores(&self) -> Vec<Arc<Core>> {
		self.routes.read().unwrap().iter().map(|r| r.core.clone()).collect()
	}

	pub fn register_client(&self, client_id: u32, core: &Arc<Core>) {
		let project_path = core.project().path.clone();
		let key = route_key(&project_path);
		self.client_routes.write().unwrap().insert(client_id, key);
	}

	pub fn unregister_client(&self, client_id: u32) {
		self.client_routes.write().unwrap().remove(&client_id);
	}

	pub fn add_route(&self, core: Arc<Core>) -> RouteInfo {
		let project_path = core.project().path.clone();
		let key = route_key(&project_path);
		let mut routes = self.routes.write().unwrap();

		routes.retain(|r| r.key != key);
		routes.push(RouteEntry {
			key: key.clone(),
			project_path,
			core: core.clone(),
		});

		route_info(&key, &core)
	}

	pub fn remove_route(&self, selector: &str) -> bool {
		let mut routes = self.routes.write().unwrap();
		let before = routes.len();
		routes.retain(|r| !matches_hint(r, selector));
		routes.len() < before
	}

	pub fn list_routes(&self) -> Vec<RouteInfo> {
		self.routes
			.read()
			.unwrap()
			.iter()
			.map(|r| route_info(&r.key, &r.core))
			.collect()
	}

	/// Resolves the target `Core` for an incoming request using:
	/// 1. Explicit `X-Polaris-Project` header or `?project=` query param
	/// 2. Explicit `?placeId=` / `?gameId=` or body `place_id`/`game_id`
	/// 3. Previously subscribed `client_id`
	/// 4. Default (only route if single-project, or first route)
	pub fn resolve(
		&self,
		req: &HttpRequest,
		client_id: Option<u32>,
		place_id: Option<u64>,
		game_id: Option<u64>,
	) -> Result<Arc<Core>, String> {
		let routes = self.routes.read().unwrap();
		if routes.is_empty() {
			return Err(String::from("No projects are currently mounted on this daemon"));
		}

		// 1. Explicit project selector (header or query)
		let project_hint = req
			.headers()
			.get("x-polaris-project")
			.and_then(|v| v.to_str().ok())
			.map(str::to_owned)
			.or_else(|| query_param(req, "project"));

		if let Some(hint) = project_hint {
			if let Some(entry) = routes.iter().find(|r| matches_hint(r, &hint)) {
				return Ok(entry.core.clone());
			}
			return Err(format!("No mounted project matches '{hint}'"));
		}

		// 2. Client ID lookup for already-subscribed Studio sessions
		if let Some(cid) = client_id {
			if let Some(key) = self.client_routes.read().unwrap().get(&cid).cloned() {
				if let Some(entry) = routes.iter().find(|r| r.key == key) {
					return Ok(entry.core.clone());
				}
			}
		}

		// 3. Match by placeId / gameId (from body or query string)
		let place_id = place_id.or_else(|| query_param(req, "placeId").and_then(|v| v.parse().ok()));
		let game_id = game_id.or_else(|| query_param(req, "gameId").and_then(|v| v.parse().ok()));

		if place_id.is_some() || game_id.is_some() {
			// Prefer exact bound match first
			if let Some(entry) = routes.iter().find(|r| {
				let p = r.core.project();
				let has_binding = p.game_id.is_some() || !p.place_ids.is_empty();
				has_binding && p.accepts_place(place_id, game_id).is_ok()
			}) {
				return Ok(entry.core.clone());
			}

			// If single-project server, return it so normal place-binding error handling fires
			if routes.len() == 1 {
				return Ok(routes[0].core.clone());
			}

			// Otherwise fall back to an unbound project if one exists
			if let Some(entry) = routes.iter().find(|r| {
				let p = r.core.project();
				p.game_id.is_none() && p.place_ids.is_empty()
			}) {
				return Ok(entry.core.clone());
			}

			return Err(format!(
				"No mounted project matches placeId={:?} gameId={:?}",
				place_id, game_id
			));
		}

		// 4. Default route
		Ok(routes[0].core.clone())
	}
}

fn route_key(path: &Path) -> String {
	path.canonicalize()
		.unwrap_or_else(|_| path.to_path_buf())
		.to_string_lossy()
		.to_lowercase()
}

fn matches_hint(entry: &RouteEntry, hint: &str) -> bool {
	let norm_hint = hint.trim().to_lowercase();
	if entry.key == norm_hint {
		return true;
	}
	if entry.core.name().to_lowercase() == norm_hint {
		return true;
	}
	if entry
		.project_path
		.to_string_lossy()
		.to_lowercase()
		.ends_with(&norm_hint)
	{
		return true;
	}
	if let Ok(canon) = Path::new(hint).canonicalize() {
		if canon.to_string_lossy().to_lowercase() == entry.key {
			return true;
		}
	}
	false
}

fn query_param(req: &HttpRequest, key: &str) -> Option<String> {
	let query = req.query_string();
	for pair in query.split('&') {
		if let Some((k, v)) = pair.split_once('=') {
			if k == key && !v.is_empty() {
				return Some(url_decode(v));
			}
		}
	}
	None
}

fn url_decode(input: &str) -> String {
	let mut out = String::with_capacity(input.len());
	let bytes = input.as_bytes();
	let mut i = 0;
	while i < bytes.len() {
		if bytes[i] == b'%' && i + 2 < bytes.len() {
			if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
				if let Ok(val) = u8::from_str_radix(hex, 16) {
					out.push(val as char);
					i += 3;
					continue;
				}
			}
		} else if bytes[i] == b'+' {
			out.push(' ');
			i += 1;
			continue;
		}
		out.push(bytes[i] as char);
		i += 1;
	}
	out
}

fn route_info(key: &str, core: &Arc<Core>) -> RouteInfo {
	let project = core.project();
	RouteInfo {
		key: key.to_owned(),
		name: project.name.clone(),
		project: project.path.to_string_lossy().to_string(),
		game_id: project.game_id,
		place_ids: project.place_ids.clone(),
		clients: core.queue().clients(),
		connected_place_id: core.place(),
		scripts_only: core.scripts_only(),
	}
}

#[get("/routes")]
pub async fn list_routes(router: web::Data<Arc<Router>>) -> impl Responder {
	HttpResponse::Ok().json(router.list_routes())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RegisterRouteRequest {
	project: PathBuf,
	#[serde(default)]
	scripts_only: Option<bool>,
}

#[post("/routes/register")]
pub async fn register_route(
	http_request: HttpRequest,
	body: web::Json<RegisterRouteRequest>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let resolved = match project::resolve(body.project.clone()) {
		Ok(path) if path.exists() => path,
		Ok(path) => return HttpResponse::NotFound().body(format!("Project file not found: {}", path.display())),
		Err(err) => return HttpResponse::BadRequest().body(err.to_string()),
	};

	let project = match Project::load(&resolved) {
		Ok(project) => project,
		Err(err) => return HttpResponse::BadRequest().body(err.to_string()),
	};

	if !project.is_place() {
		return HttpResponse::BadRequest().body("Cannot serve non-place project");
	}

	let core = match body.scripts_only {
		Some(scripts_only) => {
			Core::new_with_options(project, true, scripts_only, crate::config::Config::new().validate_luau)
		}
		None => Core::new(project, true),
	};

	match core {
		Ok(core) => {
			let info = router.add_route(Arc::new(core));
			HttpResponse::Ok().json(info)
		}
		Err(err) => HttpResponse::InternalServerError().body(err.to_string()),
	}
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UnregisterRouteRequest {
	project: String,
}

#[delete("/routes/unregister")]
pub async fn unregister_route(
	http_request: HttpRequest,
	body: web::Json<UnregisterRouteRequest>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	if router.remove_route(&body.project) {
		HttpResponse::Ok().json(serde_json::json!({ "removed": true }))
	} else {
		HttpResponse::NotFound().body("Route not found")
	}
}
