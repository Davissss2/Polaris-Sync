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
	time::{Duration, Instant},
};

use crate::{
	config::Config,
	core::Core,
	project::{self, Project},
	server::{self, Auth},
	util,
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
	workspace_dir: RwLock<Option<PathBuf>>,
	default_scripts_only: RwLock<bool>,
	default_validate_luau: RwLock<bool>,
	default_auto_accept: RwLock<bool>,
	default_watch: RwLock<bool>,
	default_initial_sync: RwLock<String>,
	default_allow_initial_push: RwLock<bool>,
	expected_playtest: RwLock<Option<(String, Instant)>>,
	/// Active on-demand non-watching project Core attached over a `--live` Studio bridge
	/// so Studio's `/snapshot` and `/write` callbacks hit the project being pulled/diffed/pushed.
	live_attached: RwLock<Option<(String, Arc<Core>)>>,
}

/// Auto-discovers all Roblox place projects inside a workspace directory
/// (e.g. `games/*/default.project.json`, falling back to `games/*/*.project.json`,
/// or a direct `<dir>/default.project.json`).
pub fn discover_workspace_projects(workspace_dir: &Path) -> Result<Vec<PathBuf>, String> {
	let root = util::strip_verbatim_prefix(
		&workspace_dir
			.canonicalize()
			.unwrap_or_else(|_| workspace_dir.to_path_buf()),
	);
	if !root.is_dir() {
		return Err(format!("Workspace directory does not exist: {}", root.display()));
	}

	let mut found: Vec<PathBuf> = Vec::new();
	let direct = root.join("default.project.json");
	if direct.is_file() {
		found.push(direct);
	}

	let entries =
		std::fs::read_dir(&root).map_err(|e| format!("Failed to read workspace directory {}: {e}", root.display()))?;

	let mut subdirs: Vec<PathBuf> = entries
		.filter_map(|e| e.ok())
		.map(|e| e.path())
		.filter(|p| p.is_dir())
		.filter(|p| {
			let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
			!name.starts_with('.') && name != "node_modules" && name != "Packages" && name != "target"
		})
		.collect();
	subdirs.sort();

	for dir in subdirs {
		let candidate = dir.join("default.project.json");
		if candidate.is_file() {
			found.push(candidate);
			continue;
		}
		if let Ok(inner) = std::fs::read_dir(&dir) {
			let mut alt: Vec<PathBuf> = inner
				.filter_map(|e| e.ok())
				.map(|e| e.path())
				.filter(|p| {
					p.is_file()
						&& p.file_name()
							.and_then(|n| n.to_str())
							.is_some_and(|n| n.ends_with(".project.json"))
				})
				.collect();
			alt.sort();
			if let Some(first) = alt.into_iter().next() {
				found.push(first);
			}
		}
	}

	Ok(found)
}

impl Router {
	pub fn single(core: Arc<Core>) -> Self {
		let project_path = util::strip_verbatim_prefix(&core.project().path);
		let key = route_key(&project_path);
		let scripts_only = core.scripts_only();
		let validate_luau = core.validate_luau();
		let auto_accept = core.consent().is_auto_accept() || util::env_yes();
		let initial_sync = core.initial_sync_mode();
		let allow_initial_push = core.consent().is_allow_initial_push();

		Self {
			routes: RwLock::new(vec![RouteEntry {
				key,
				project_path,
				core,
			}]),
			client_routes: RwLock::new(HashMap::new()),
			workspace_dir: RwLock::new(None),
			default_scripts_only: RwLock::new(scripts_only),
			default_validate_luau: RwLock::new(validate_luau),
			default_auto_accept: RwLock::new(auto_accept),
			default_watch: RwLock::new(true),
			default_initial_sync: RwLock::new(initial_sync),
			default_allow_initial_push: RwLock::new(allow_initial_push),
			expected_playtest: RwLock::new(None),
			live_attached: RwLock::new(None),
		}
	}

	pub fn multi(cores: Vec<Arc<Core>>) -> Self {
		let scripts_only = cores.first().is_some_and(|c| c.scripts_only());
		let validate_luau = cores.first().is_none_or(|c| c.validate_luau());
		let auto_accept = cores.first().is_some_and(|c| c.consent().is_auto_accept()) || util::env_yes();
		let initial_sync = cores
			.first()
			.map(|c| c.initial_sync_mode())
			.unwrap_or_else(|| String::from("none"));
		let allow_initial_push = cores.first().is_some_and(|c| c.consent().is_allow_initial_push());
		let entries = cores
			.into_iter()
			.map(|core| {
				let project_path = util::strip_verbatim_prefix(&core.project().path);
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
			workspace_dir: RwLock::new(None),
			default_scripts_only: RwLock::new(scripts_only),
			default_validate_luau: RwLock::new(validate_luau),
			default_auto_accept: RwLock::new(auto_accept),
			default_watch: RwLock::new(true),
			default_initial_sync: RwLock::new(initial_sync),
			default_allow_initial_push: RwLock::new(allow_initial_push),
			expected_playtest: RwLock::new(None),
			live_attached: RwLock::new(None),
		}
	}

	pub fn with_workspace_dir(self, dir: PathBuf) -> Self {
		*self.workspace_dir.write().unwrap() = Some(util::strip_verbatim_prefix(&dir));
		self
	}

	pub fn with_default_scripts_only(self, enabled: bool) -> Self {
		*self.default_scripts_only.write().unwrap() = enabled;
		self
	}

	pub fn with_default_validate_luau(self, enabled: bool) -> Self {
		*self.default_validate_luau.write().unwrap() = enabled;
		self
	}

	pub fn with_default_auto_accept(self, enabled: bool) -> Self {
		*self.default_auto_accept.write().unwrap() = enabled;
		self
	}

	pub fn set_default_watch(&self, enabled: bool) {
		*self.default_watch.write().unwrap() = enabled;
	}

	pub fn set_default_initial_sync(&self, mode: String, allow_initial_push: bool) {
		*self.default_initial_sync.write().unwrap() = mode;
		*self.default_allow_initial_push.write().unwrap() = allow_initial_push;
	}

	pub fn with_default_watch(self, enabled: bool) -> Self {
		self.set_default_watch(enabled);
		self
	}

	pub fn with_default_initial_sync(self, mode: String, allow_initial_push: bool) -> Self {
		self.set_default_initial_sync(mode, allow_initial_push);
		self
	}

	pub fn default_scripts_only(&self) -> bool {
		*self.default_scripts_only.read().unwrap()
	}

	pub fn default_validate_luau(&self) -> bool {
		*self.default_validate_luau.read().unwrap()
	}

	pub fn default_auto_accept(&self) -> bool {
		*self.default_auto_accept.read().unwrap()
	}

	pub fn default_watch(&self) -> bool {
		*self.default_watch.read().unwrap()
	}

	pub fn default_initial_sync(&self) -> String {
		self.default_initial_sync.read().unwrap().clone()
	}

	pub fn default_allow_initial_push(&self) -> bool {
		*self.default_allow_initial_push.read().unwrap()
	}

	pub fn workspace_dir(&self) -> Option<PathBuf> {
		self.workspace_dir.read().unwrap().clone()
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

	/// Resolves the target `Core` for Studio plugin sync callbacks (`/snapshot`, `/write`).
	/// When running in `--live` mode and an on-demand project sync (`pull`/`diff`/`push`/`sync-file`)
	/// is active, returns that attached project `Core` so snapshot/write hit the right disk project.
	pub fn resolve_plugin_sync_core(&self, req: &HttpRequest, client_id: Option<u32>) -> Result<Arc<Core>, String> {
		let base = self.resolve(req, client_id, None, None)?;
		if base.live_only() {
			if let Some((_, attached)) = self.live_attached.read().unwrap().as_ref() {
				return Ok(attached.clone());
			}
		}
		Ok(base)
	}

	/// Resolves the target `Core` for project-backed sync endpoints (`/pull`, `/diff`, `/push`,
	/// `/sync-file`, `/sync-files`). When running on `polaris serve --live` and the request passes
	/// `X-Polaris-Project` (or `?project=`), attaches an on-demand non-watching `Core` sharing the
	/// live Studio connection after validating `placeId`/`gameId` against `default.project.json`.
	pub fn resolve_for_project_sync(
		&self,
		req: &HttpRequest,
		scripts_only_override: Option<bool>,
		require_write_binding: bool,
	) -> Result<Arc<Core>, (actix_web::http::StatusCode, &'static str, String)> {
		use actix_web::http::StatusCode;

		let project_hint = req
			.headers()
			.get("x-polaris-project")
			.and_then(|v| v.to_str().ok())
			.map(str::to_owned)
			.or_else(|| query_param(req, "project"));

		match self.resolve(req, None, None, None) {
			Ok(core) if !core.live_only() => return Ok(core),
			Ok(live_core) => {
				// Matched the live-only route directly (no project hint provided)
				let Some(hint) = project_hint else {
					return Err((
						StatusCode::BAD_REQUEST,
						"LIVE_ONLY_MODE",
						String::from(
							"Session is running in live-only mode (no local project on disk). Pass a [PROJECT] path (or `--project <path>`) to run pull/diff/push/ship/sync-file directly over `--live`.",
						),
					));
				};
				return self.attach_live_project(&live_core, &hint, scripts_only_override, require_write_binding);
			}
			Err(err) => {
				// If a project hint was supplied against a `--live` bridge, attach it on demand
				// instead of failing with "No mounted project matches ...".
				let live_core = {
					let routes = self.routes.read().unwrap();
					routes.iter().find(|r| r.core.live_only()).map(|r| r.core.clone())
				};
				if let (Some(live_core), Some(hint)) = (live_core, project_hint) {
					return self.attach_live_project(&live_core, &hint, scripts_only_override, require_write_binding);
				}
				Err((StatusCode::NOT_FOUND, "PROJECT_NOT_FOUND", err))
			}
		}
	}

	fn attach_live_project(
		&self,
		live_core: &Arc<Core>,
		hint: &str,
		scripts_only_override: Option<bool>,
		require_write_binding: bool,
	) -> Result<Arc<Core>, (actix_web::http::StatusCode, &'static str, String)> {
		use actix_web::http::StatusCode;

		let proj_path = crate::project::resolve(PathBuf::from(hint)).map_err(|e| {
			(
				StatusCode::NOT_FOUND,
				"PROJECT_NOT_FOUND",
				format!("Failed to resolve project '{hint}': {e}"),
			)
		})?;
		let proj = Project::load(&proj_path).map_err(|e| {
			(
				StatusCode::BAD_REQUEST,
				"PROJECT_LOAD_FAILED",
				format!("Failed to load {}: {e}", proj_path.display()),
			)
		})?;
		if !proj.is_place() {
			return Err((
				StatusCode::BAD_REQUEST,
				"NOT_A_PLACE",
				format!("{} is not a place project", proj_path.display()),
			));
		}

		// Validate placeId/gameId against the live connected Studio session
		let live_place = live_core.place();
		let live_game = live_core.game_id();
		if let Err(reason) = proj.accepts_place(live_place, live_game) {
			return Err((StatusCode::CONFLICT, "PLACE_MISMATCH", reason));
		}
		if require_write_binding {
			if let Err((code, reason)) = proj.check_strict_place_binding(live_place, live_game) {
				return Err((StatusCode::CONFLICT, code, reason));
			}
		}

		let effective_scripts_only = scripts_only_override
			.unwrap_or_else(|| Config::project_scripts_only(&proj.workspace_dir).unwrap_or(false) || self.default_scripts_only());
		let validate_luau = self.default_validate_luau();

		let core = Arc::new(
			Core::new_on_live_bridge(proj, live_core, effective_scripts_only, validate_luau).map_err(|e| {
				(
					StatusCode::INTERNAL_SERVER_ERROR,
					"LIVE_PROJECT_INIT_FAILED",
					format!("Failed to initialize project '{}' on live bridge: {e}", proj_path.display()),
				)
			})?,
		);
		*self.live_attached.write().unwrap() = Some((route_key(&proj_path), core.clone()));
		Ok(core)
	}

	/// Resolves the target `Core` for an incoming request using:
	/// 1. Explicit `X-Polaris-Project` header or `?project=` query param
	/// 2. Previously subscribed `client_id`
	/// 3. Exact `placeId` / `gameId` match (ignoring 0 for unpublished local places)
	/// 4. `placeName` match against project name or folder name
	/// 5. Connected Studio client fallback (for CLI/MCP calls without explicit `--project`)
	/// 6. Single-route or unbound fallback / first route
	pub fn resolve(
		&self,
		req: &HttpRequest,
		client_id: Option<u32>,
		place_id: Option<u64>,
		game_id: Option<u64>,
	) -> Result<Arc<Core>, String> {
		self.resolve_with_name(req, client_id, place_id, game_id, None)
	}

	pub fn resolve_with_name(
		&self,
		req: &HttpRequest,
		client_id: Option<u32>,
		place_id: Option<u64>,
		game_id: Option<u64>,
		place_name: Option<&str>,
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

		// 3. Match by placeId / gameId (from body or query string, ignoring 0)
		let place_id = place_id
			.or_else(|| query_param(req, "placeId").and_then(|v| v.parse().ok()))
			.filter(|&id| id != 0);
		let game_id = game_id
			.or_else(|| query_param(req, "gameId").and_then(|v| v.parse().ok()))
			.filter(|&id| id != 0);

		if place_id.is_some() || game_id.is_some() {
			// Prefer exact bound match first (placeId exact match > gameId match)
			if let Some(pid) = place_id {
				if let Some(entry) = routes.iter().find(|r| r.core.project().place_ids.contains(&pid)) {
					return Ok(entry.core.clone());
				}
			}
			if let Some(entry) = routes.iter().find(|r| {
				let p = r.core.project();
				let has_binding = p.game_id.is_some() || !p.place_ids.is_empty();
				has_binding && p.accepts_place(place_id, game_id).is_ok()
			}) {
				return Ok(entry.core.clone());
			}
		}

		// 4. Match by placeName (useful for local unpublished .rbxl files where placeId == 0)
		let owned_name = place_name.map(str::to_owned).or_else(|| query_param(req, "placeName"));
		if let Some(ref raw_name) = owned_name {
			let norm = normalize_place_name(raw_name);
			if !norm.is_empty() && norm != "place1" && norm != "baseplate" && norm != "game" {
				if let Some(entry) = routes.iter().find(|r| matches_place_name(r, &norm)) {
					return Ok(entry.core.clone());
				}
			}
		}

		if place_id.is_some() || game_id.is_some() {
			// If single-project server, return it so normal place-binding error handling fires
			if routes.len() == 1 {
				return Ok(routes[0].core.clone());
			}

			// Hard anti-cross-push lock (E_UNBOUND_PLACE): in multi-project/workspace mode,
			// NEVER fall back to an unbound project when Studio reports a published placeId/gameId.
			return Err(format!(
				"E_UNBOUND_PLACE: No mounted project matches placeId={:?} gameId={:?}. Refusing fallback to an unbound project to prevent cross-project overwrites. Run `polaris bind <project> --place-id {}` or `polaris bootstrap <dir> --from-studio`.",
				place_id,
				game_id,
				place_id.unwrap_or(0)
			));
		}

		// 5. For CLI/MCP requests without a project or place hint in multi-project mode,
		// prefer whichever mounted route currently has a connected Studio editor!
		if routes.len() > 1 {
			if let Some(entry) = routes.iter().find(|r| !r.core.queue().active_edit_clients().is_empty()) {
				return Ok(entry.core.clone());
			}
			if let Some(entry) = routes.iter().find(|r| !r.core.queue().clients().is_empty()) {
				return Ok(entry.core.clone());
			}
		}

		// 6. Default route
		Ok(routes[0].core.clone())
	}

	/// Returns the route that currently has an attached Studio client, if any.
	pub fn connected_core(&self) -> Option<Arc<Core>> {
		let routes = self.routes.read().unwrap();
		if let Some(entry) = routes.iter().find(|r| !r.core.queue().active_edit_clients().is_empty()) {
			return Some(entry.core.clone());
		}
		if let Some(entry) = routes.iter().find(|r| !r.core.queue().clients().is_empty()) {
			return Some(entry.core.clone());
		}
		None
	}

	/// Marks a route as expecting an incoming Playtest server bridge (set right before
	/// `smoke-play` sends F5 so multi-Studio workspaces route `placeId=0` / generic-name
	/// Playtest bridges to the exact target project instead of alphabetically first).
	pub fn set_expected_playtest(&self, core: &Arc<Core>) {
		let key = route_key(&core.project().path);
		*self.expected_playtest.write().unwrap() = Some((key, Instant::now()));
	}

	pub fn clear_expected_playtest_if_matches(&self, core: &Arc<Core>) {
		let key = route_key(&core.project().path);
		let mut slot = self.expected_playtest.write().unwrap();
		if slot.as_ref().is_some_and(|(k, _)| k == &key) {
			*slot = None;
		}
	}

	/// Resolves the target route for an incoming Playtest `server` / `client` bridge.
	/// Priority:
	/// 1. Explicit `X-Polaris-Project` / `?project=` hint
	/// 2. Exact `placeId` / `gameId` match against mounted routes
	/// 3. Non-generic `placeName` match (ignoring `place1`, `baseplate`, `game`)
	/// 4. Recently marked `expected_playtest` route (within 45s from `smoke-play`)
	/// 5. Route already in Playtest mode (`is_in_play_mode()` or active `server` bridge)
	/// 6. Active connected Studio editor fallback / default route
	pub fn resolve_playtest_bridge(
		&self,
		req: &HttpRequest,
		place_id: Option<u64>,
		game_id: Option<u64>,
		place_name: Option<&str>,
	) -> Result<Arc<Core>, String> {
		let routes = self.routes.read().unwrap();
		if routes.is_empty() {
			return Err(String::from("No projects are currently mounted on this daemon"));
		}

		// 1. Explicit project selector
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

		// 2. Exact placeId / gameId match
		let place_id = place_id
			.or_else(|| query_param(req, "placeId").and_then(|v| v.parse().ok()))
			.filter(|&id| id != 0);
		let game_id = game_id
			.or_else(|| query_param(req, "gameId").and_then(|v| v.parse().ok()))
			.filter(|&id| id != 0);

		if let Some(pid) = place_id {
			if let Some(entry) = routes.iter().find(|r| r.core.project().place_ids.contains(&pid)) {
				return Ok(entry.core.clone());
			}
		}
		if place_id.is_some() || game_id.is_some() {
			if let Some(entry) = routes.iter().find(|r| {
				let p = r.core.project();
				let has_binding = p.game_id.is_some() || !p.place_ids.is_empty();
				has_binding && p.accepts_place(place_id, game_id).is_ok()
			}) {
				return Ok(entry.core.clone());
			}
		}

		// 3. Non-generic placeName match
		let owned_name = place_name.map(str::to_owned).or_else(|| query_param(req, "placeName"));
		if let Some(ref raw_name) = owned_name {
			let norm = normalize_place_name(raw_name);
			if !norm.is_empty() && norm != "place1" && norm != "baseplate" && norm != "game" {
				if let Some(entry) = routes.iter().find(|r| matches_place_name(r, &norm)) {
					return Ok(entry.core.clone());
				}
			}
		}

		// 4. Expected playtest target set by `smoke-play` right before pressing F5
		if let Some((expected_key, set_at)) = self.expected_playtest.read().unwrap().as_ref() {
			if set_at.elapsed() <= Duration::from_secs(45) {
				if let Some(entry) = routes.iter().find(|r| &r.key == expected_key) {
					return Ok(entry.core.clone());
				}
			}
		}

		// 5. Route already marked in Playtest mode or already hosting a server bridge
		if let Some(entry) = routes
			.iter()
			.find(|r| r.core.is_in_play_mode() || r.core.queue().has_client_with_role("server"))
		{
			return Ok(entry.core.clone());
		}

		// 6. Fallback to active connected edit client or first route
		if let Some(entry) = routes.iter().find(|r| !r.core.queue().active_edit_clients().is_empty()) {
			return Ok(entry.core.clone());
		}
		if let Some(entry) = routes.iter().find(|r| !r.core.queue().clients().is_empty()) {
			return Ok(entry.core.clone());
		}
		Ok(routes[0].core.clone())
	}

	/// Fallback for Playtest `server` / `client` bridges whose DataModel may report
	/// `placeId=0` or a generic name during Team Create startup: attach to the route
	/// that already owns an active Studio `server` or `edit` session.
	pub fn resolve_active_studio_core(&self) -> Option<Arc<Core>> {
		let routes = self.routes.read().unwrap();
		if routes.is_empty() {
			return None;
		}
		if let Some((expected_key, set_at)) = self.expected_playtest.read().unwrap().as_ref() {
			if set_at.elapsed() <= Duration::from_secs(45) {
				if let Some(entry) = routes.iter().find(|r| &r.key == expected_key) {
					return Some(entry.core.clone());
				}
			}
		}
		if let Some(entry) = routes
			.iter()
			.find(|r| r.core.is_in_play_mode() || r.core.queue().has_client_with_role("server"))
		{
			return Some(entry.core.clone());
		}
		if let Some(entry) = routes.iter().find(|r| !r.core.queue().active_edit_clients().is_empty()) {
			return Some(entry.core.clone());
		}
		if let Some(entry) = routes.iter().find(|r| !r.core.queue().clients().is_empty()) {
			return Some(entry.core.clone());
		}
		Some(routes[0].core.clone())
	}

	/// Reloads `placeIds`/`gameId` bindings from disk on an already-mounted route.
	pub fn reload_binding(&self, selector: &str) -> Result<RouteInfo, String> {
		let routes = self.routes.read().unwrap();
		let entry = routes
			.iter()
			.find(|r| matches_hint(r, selector))
			.ok_or_else(|| format!("No mounted project matches '{selector}'"))?;
		entry
			.core
			.reload_project_binding()
			.map_err(|e| format!("Failed to reload project binding: {e}"))?;
		let ws_dir = entry.core.project().workspace_dir.clone();
		let daemon_scripts_only = self.default_scripts_only();
		if let Some(proj_scripts_only) = Config::project_scripts_only(&ws_dir) {
			entry.core.set_scripts_only(daemon_scripts_only || proj_scripts_only);
		} else if daemon_scripts_only {
			entry.core.set_scripts_only(true);
		}
		Ok(route_info(&entry.key, &entry.core))
	}

	/// Re-scans the configured workspace directory (if any), mounts newly added projects,
	/// and refreshes `placeIds`/`gameId` bindings on existing routes.
	pub fn rescan_workspace(&self) -> Result<Vec<RouteInfo>, String> {
		let Some(ws_dir) = self.workspace_dir() else {
			return Ok(self.list_routes());
		};
		let discovered = discover_workspace_projects(&ws_dir)?;
		let daemon_scripts_only = self.default_scripts_only();
		let validate_luau = self.default_validate_luau();
		let auto_accept = self.default_auto_accept() || util::env_yes();
		let watch = self.default_watch();
		let initial_sync = self.default_initial_sync();
		let allow_initial_push = self.default_allow_initial_push();

		for path in discovered {
			let key = route_key(&path);
			let existing = {
				let routes = self.routes.read().unwrap();
				routes.iter().find(|r| r.key == key).map(|r| r.core.clone())
			};
			if let Some(core) = existing {
				let _ = core.reload_project_binding();
				let proj_dir = core.project().workspace_dir.clone();
				if daemon_scripts_only || Config::project_scripts_only(&proj_dir).unwrap_or(false) {
					core.set_scripts_only(true);
				}
				continue;
			}
			if let Ok(proj) = Project::load(&path) {
				if proj.is_place() {
					let effective_scripts_only = daemon_scripts_only
						|| Config::project_scripts_only(&proj.workspace_dir).unwrap_or(false)
						|| Config::new().scripts_only;
					if let Ok(core) = Core::new_with_options(proj, watch, effective_scripts_only, validate_luau) {
						core.set_initial_sync_mode(&initial_sync);
						core.consent().set_allow_initial_push(allow_initial_push);
						if auto_accept {
							core.consent().set_auto_accept(true);
						}
						self.add_route(Arc::new(core));
					}
				}
			}
		}

		Ok(self.list_routes())
	}
}

fn normalize_place_name(raw: &str) -> String {
	let trimmed = raw.trim().trim_end_matches(".rbxlx").trim_end_matches(".rbxl").trim();
	trimmed
		.chars()
		.filter(|c| c.is_ascii_alphanumeric())
		.map(|c| c.to_ascii_lowercase())
		.collect()
}

fn matches_place_name(entry: &RouteEntry, norm_place: &str) -> bool {
	if normalize_place_name(&entry.core.name()) == norm_place {
		return true;
	}
	if let Some(folder) = entry
		.project_path
		.parent()
		.and_then(|p| p.file_name())
		.and_then(|n| n.to_str())
	{
		if normalize_place_name(folder) == norm_place {
			return true;
		}
	}
	false
}

fn route_key(path: &Path) -> String {
	util::strip_verbatim_prefix(&path.canonicalize().unwrap_or_else(|_| path.to_path_buf()))
		.to_string_lossy()
		.to_lowercase()
}

fn matches_hint(entry: &RouteEntry, hint: &str) -> bool {
	let cleaned_hint = util::strip_verbatim_prefix(Path::new(hint.trim()));
	let norm_hint = cleaned_hint.to_string_lossy().to_lowercase();
	if entry.key == norm_hint {
		return true;
	}
	if entry.core.name().to_lowercase() == norm_hint {
		return true;
	}
	if let Some(folder) = entry
		.project_path
		.parent()
		.and_then(|p| p.file_name())
		.and_then(|n| n.to_str())
	{
		if folder.to_lowercase() == norm_hint {
			return true;
		}
	}
	if util::strip_verbatim_prefix(&entry.project_path)
		.to_string_lossy()
		.to_lowercase()
		.ends_with(&norm_hint)
	{
		return true;
	}
	if let Ok(canon) = Path::new(hint.trim()).canonicalize() {
		let canon_str = util::strip_verbatim_prefix(&canon).to_string_lossy().to_lowercase();
		if canon_str == entry.key {
			return true;
		}
		if let Some(parent) = entry.project_path.parent() {
			if let Ok(parent_canon) = parent.canonicalize() {
				if util::strip_verbatim_prefix(&parent_canon)
					.to_string_lossy()
					.to_lowercase()
					== canon_str
				{
					return true;
				}
			}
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
		project: util::strip_verbatim_prefix(&project.path).to_string_lossy().to_string(),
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

	let daemon_scripts_only = router.default_scripts_only();
	let project_scripts_only = Config::project_scripts_only(&project.workspace_dir).unwrap_or(false);
	let effective_scripts_only = body
		.scripts_only
		.unwrap_or_else(|| daemon_scripts_only || project_scripts_only || Config::new().scripts_only);
	let validate_luau = router.default_validate_luau();
	let auto_accept = router.default_auto_accept() || util::env_yes();
	let watch = router.default_watch();
	let initial_sync = router.default_initial_sync();
	let allow_initial_push = router.default_allow_initial_push();

	let core = Core::new_with_options(project, watch, effective_scripts_only, validate_luau);

	match core {
		Ok(core) => {
			core.set_initial_sync_mode(&initial_sync);
			core.consent().set_allow_initial_push(allow_initial_push);
			if auto_accept {
				core.consent().set_auto_accept(true);
			}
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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReloadRouteRequest {
	project: String,
}

#[post("/routes/reload")]
pub async fn reload_route(
	http_request: HttpRequest,
	body: web::Json<ReloadRouteRequest>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	match router.reload_binding(&body.project) {
		Ok(info) => HttpResponse::Ok().json(info),
		Err(err) => HttpResponse::NotFound().body(err),
	}
}

#[post("/routes/rescan")]
pub async fn rescan_workspace(
	http_request: HttpRequest,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	match router.rescan_workspace() {
		Ok(routes) => HttpResponse::Ok().json(routes),
		Err(err) => HttpResponse::InternalServerError().body(err),
	}
}

#[post("/playtest/expect")]
pub async fn expect_playtest(
	http_request: HttpRequest,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	match router.resolve(&http_request, None, None, None) {
		Ok(core) => {
			router.set_expected_playtest(&core);
			HttpResponse::Ok().json(serde_json::json!({
				"ok": true,
				"project": core.project().name,
			}))
		}
		Err(err) => HttpResponse::NotFound().body(err),
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::fs;

	#[test]
	fn discovers_workspace_projects_deterministically() {
		let root = std::env::temp_dir().join(format!("polaris_ws_test_{}", std::process::id()));
		let _ = fs::remove_dir_all(&root);
		fs::create_dir_all(root.join("AlphaGame")).unwrap();
		fs::create_dir_all(root.join("BetaGame")).unwrap();
		fs::create_dir_all(root.join(".hidden")).unwrap();
		fs::write(root.join("AlphaGame/default.project.json"), "{}").unwrap();
		fs::write(root.join("BetaGame/custom.project.json"), "{}").unwrap();
		fs::write(root.join(".hidden/default.project.json"), "{}").unwrap();

		let found = discover_workspace_projects(&root).unwrap();
		assert_eq!(found.len(), 2);
		assert!(
			found[0].ends_with("AlphaGame/default.project.json")
				|| found[0].ends_with("AlphaGame\\default.project.json")
		);
		assert!(
			found[1].ends_with("BetaGame/custom.project.json") || found[1].ends_with("BetaGame\\custom.project.json")
		);

		let _ = fs::remove_dir_all(&root);
	}

	#[test]
	fn normalizes_place_names_for_routing() {
		assert_eq!(normalize_place_name("SoulBlade.rbxl"), "soulblade");
		assert_eq!(normalize_place_name("  Soul Blade  "), "soulblade");
	}
}
