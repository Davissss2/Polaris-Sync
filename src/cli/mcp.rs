//! Built-in Model Context Protocol (MCP) server over stdio JSON-RPC 2.0.
//!
//! Lets AI agents (Antigravity, Claude, Cursor, Codex, etc.) drive Polaris
//! atomically without fragile shell wrappers or manual clicks.

use anyhow::Result;
use clap::Parser;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
	io::{self, BufRead, Write},
	path::{Path, PathBuf},
	sync::{Arc, Mutex, OnceLock, RwLock},
	thread,
	time::{Duration, Instant},
};

use crate::{
	cli::{
		audit_assets, bind, bootstrap, check, client_util, consent, diff, exec, import_rbxmx, pull, pull_instance,
		push, push_instance, resolve_assets, save, serve, ship, smoke_play, snapshot, status, stop, sync_file,
	},
	config::Config,
	ext::PathExt,
	plugin_target,
	project::{self, Project},
	server, sessions,
};

static MCP_WORKSPACE_ROOT: OnceLock<RwLock<Option<PathBuf>>> = OnceLock::new();

/// Default per-call UTF-8 byte ceiling for MCP tool responses. Keeps context lean
/// (mirrors agy-fast's ~8KB cap); callers can opt-in up to `MAX_MCP_MAX_CHARS` via `maxChars`.
const DEFAULT_MCP_MAX_CHARS: usize = 6_500;
const MAX_MCP_MAX_CHARS: usize = 32_000;
const COMPACT_LOG_LINE_CHARS: usize = 400;
const TARGET_CACHE_TTL: Duration = Duration::from_secs(5);

struct CachedTarget {
	cached_at: Instant,
	project_key: Option<PathBuf>,
	target: client_util::TargetSession,
}

static MCP_TARGET_CACHE: OnceLock<Mutex<Option<CachedTarget>>> = OnceLock::new();

fn target_cache_cell() -> &'static Mutex<Option<CachedTarget>> {
	MCP_TARGET_CACHE.get_or_init(|| Mutex::new(None))
}

fn invalidate_target_cache() {
	if let Ok(mut guard) = target_cache_cell().lock() {
		*guard = None;
	}
}

fn get_cached_target(project_key: Option<&PathBuf>) -> Option<client_util::TargetSession> {
	let guard = target_cache_cell().lock().ok()?;
	let entry = guard.as_ref()?;
	if entry.cached_at.elapsed() > TARGET_CACHE_TTL {
		return None;
	}
	if entry.project_key.as_ref() != project_key {
		return None;
	}
	Some(entry.target.clone())
}

fn store_cached_target(project_key: Option<PathBuf>, target: &client_util::TargetSession) {
	if let Ok(mut guard) = target_cache_cell().lock() {
		*guard = Some(CachedTarget {
			cached_at: Instant::now(),
			project_key,
			target: target.clone(),
		});
	}
}

fn enforce_mcp_char_budget(text: String, max_chars: usize, tool_name: &str) -> String {
	if text.len() <= max_chars {
		return text;
	}
	let reserve = 150usize;
	let mut cut = max_chars.saturating_sub(reserve).min(text.len());
	while cut > 0 && !text.is_char_boundary(cut) {
		cut -= 1;
	}
	// Prefer trimming at a newline boundary so lines aren't chopped in half.
	if let Some(nl) = text[..cut].rfind('\n') {
		if nl >= cut / 2 {
			cut = nl;
		}
	}
	let omitted = text.len().saturating_sub(cut);
	let suggested = (max_chars.saturating_mul(2)).min(MAX_MCP_MAX_CHARS);
	format!(
		"{}\n... <truncated {omitted}B from {tool_name}; narrow with path/depth/filter/startLine or pass maxChars={suggested}>",
		&text[..cut]
	)
}

fn workspace_root_cell() -> &'static RwLock<Option<PathBuf>> {
	MCP_WORKSPACE_ROOT.get_or_init(|| RwLock::new(None))
}

fn parse_file_uri_to_path(uri: &str) -> Option<PathBuf> {
	let raw = uri.strip_prefix("file://")?;
	// Handle file:///C:/... on Windows as well as file:///home/... on Unix
	let decoded = raw.replace("%20", " ");
	#[cfg(target_os = "windows")]
	{
		let trimmed = decoded.trim_start_matches('/');
		if trimmed.len() >= 2 && trimmed.as_bytes()[1] == b':' {
			return Some(PathBuf::from(trimmed.replace('/', "\\")));
		}
	}
	Some(PathBuf::from(decoded))
}

fn record_mcp_workspace_root(params: &Value) {
	let candidate = params
		.get("workspaceFolders")
		.and_then(Value::as_array)
		.and_then(|arr| arr.first())
		.and_then(|f| f.get("uri"))
		.and_then(Value::as_str)
		.and_then(parse_file_uri_to_path)
		.or_else(|| {
			params
				.get("rootUri")
				.and_then(Value::as_str)
				.and_then(parse_file_uri_to_path)
		})
		.or_else(|| params.get("rootPath").and_then(Value::as_str).map(PathBuf::from));

	if let Some(path) = candidate {
		if path.exists() {
			if let Ok(mut guard) = workspace_root_cell().write() {
				*guard = Some(path);
			}
		}
	}
}

fn get_mcp_workspace_root() -> Option<PathBuf> {
	workspace_root_cell().read().ok().and_then(|g| g.clone())
}

/// Start built-in Model Context Protocol (MCP) server over stdio
#[derive(Parser)]
pub struct Mcp {
	/// Default project path used when tool calls omit `project`
	#[arg(short = 'p', long)]
	project: Option<PathBuf>,
}

#[derive(Deserialize)]
struct RpcRequest {
	#[allow(dead_code)]
	jsonrpc: Option<String>,
	#[serde(default)]
	id: Option<Value>,
	method: String,
	#[serde(default)]
	params: Value,
}

#[derive(Serialize)]
pub struct RpcResponse {
	jsonrpc: &'static str,
	id: Value,
	#[serde(skip_serializing_if = "Option::is_none")]
	result: Option<Value>,
	#[serde(skip_serializing_if = "Option::is_none")]
	error: Option<RpcError>,
}

#[derive(Serialize)]
pub struct RpcError {
	code: i32,
	message: String,
}

impl Mcp {
	pub fn main(self) -> Result<()> {
		let stdin = io::stdin();
		let out = Arc::new(Mutex::new(io::stdout()));
		let active_project = Arc::new(Mutex::new(self.project));
		let mut workers: Vec<thread::JoinHandle<()>> = Vec::new();

		let write_line = |out: &Arc<Mutex<io::Stdout>>, line: &str| {
			if let Ok(mut guard) = out.lock() {
				let _ = writeln!(guard, "{line}");
				let _ = guard.flush();
			}
		};

		for line in stdin.lock().lines() {
			workers.retain(|h| !h.is_finished());

			let line = match line {
				Ok(l) => l,
				Err(_) => break,
			};
			let trimmed = line.trim();
			if trimmed.is_empty() {
				continue;
			}

			let req: RpcRequest = match serde_json::from_str(trimmed) {
				Ok(r) => r,
				Err(err) => {
					let resp = RpcResponse {
						jsonrpc: "2.0",
						id: Value::Null,
						result: None,
						error: Some(RpcError {
							code: -32700,
							message: format!("Parse error: {err}"),
						}),
					};
					if let Ok(encoded) = serde_json::to_string(&resp) {
						write_line(&out, &encoded);
					}
					continue;
				}
			};

			// Notifications (no id, e.g. initialized / notifications/cancelled) require no response
			let Some(id) = req.id else {
				continue;
			};

			// Fast control methods answer immediately without blocking behind long Studio RPCs
			if matches!(req.method.as_str(), "initialize" | "ping" | "tools/list") {
				let mut dummy = None;
				let response = handle_rpc_request(id, &req.method, &req.params, &mut dummy);
				if let Ok(encoded) = serde_json::to_string(&response) {
					write_line(&out, &encoded);
				}
				continue;
			}

			let out_clone = Arc::clone(&out);
			let project_clone = Arc::clone(&active_project);
			let method = req.method;
			let params = req.params;

			workers.push(thread::spawn(move || {
				let mut proj_snapshot = project_clone.lock().ok().and_then(|g| g.clone());
				let prev = proj_snapshot.clone();
				let response = handle_rpc_request(id, &method, &params, &mut proj_snapshot);
				if proj_snapshot != prev && proj_snapshot.is_some() {
					if let Ok(mut guard) = project_clone.lock() {
						if *guard == prev || guard.is_none() {
							*guard = proj_snapshot;
						}
					}
				}
				if let Ok(encoded) = serde_json::to_string(&response) {
					if let Ok(mut guard) = out_clone.lock() {
						let _ = writeln!(guard, "{encoded}");
						let _ = guard.flush();
					}
				}
			}));
		}

		for handle in workers {
			let _ = handle.join();
		}

		Ok(())
	}
}

pub fn handle_rpc_request(
	id: Value,
	method: &str,
	params: &Value,
	default_project: &mut Option<PathBuf>,
) -> RpcResponse {
	match method {
		"initialize" => {
			record_mcp_workspace_root(params);
			RpcResponse {
				jsonrpc: "2.0",
				id,
				result: Some(json!({
					"protocolVersion": "2024-11-05",
					"capabilities": {
						"tools": {}
					},
					"serverInfo": {
						"name": "polaris",
						"version": env!("CARGO_PKG_VERSION")
					},
					"instructions": "Polaris syncs local Roblox projects with live Studio (auto-detecting `games/` workspaces with `--scripts-only` by default, or falling back to a live bridge). Relative paths resolve automatically and `project` latches per session. Prefer narrow queries to save tokens: `polaris_diagnose(scope='health')` (use `'ui'`/`'perf'`/`'remotes'`/`'physics'` only when needed), `polaris_tree(path='Workspace.Map', depth=2)`, `polaris_project_map(filter=...)`, and `polaris_batch` to bundle multi-reads. Prefer native tools over `polaris_exec`. All tools return compact plain text capped at ~6.5KB by default (`maxChars` up to 32000 or `compact=false` for raw JSON)."
				})),
				error: None,
			}
		}
		"ping" => RpcResponse {
			jsonrpc: "2.0",
			id,
			result: Some(json!({})),
			error: None,
		},
		"tools/list" => RpcResponse {
			jsonrpc: "2.0",
			id,
			result: Some(json!({ "tools": tool_definitions() })),
			error: None,
		},
		"tools/call" => {
			let tool_name = params.get("name").and_then(Value::as_str).unwrap_or("");
			let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
			let max_chars = opt_usize(&args, "maxChars")
				.unwrap_or(DEFAULT_MCP_MAX_CHARS)
				.clamp(512, MAX_MCP_MAX_CHARS);

			match dispatch_tool(tool_name, &args, default_project) {
				Ok((val, is_error)) => {
					let raw_text = match &val {
						Value::String(s) => s.clone(),
						other => serde_json::to_string(other).unwrap_or_else(|_| other.to_string()),
					};
					let text = enforce_mcp_char_budget(raw_text, max_chars, tool_name);
					RpcResponse {
						jsonrpc: "2.0",
						id,
						result: Some(json!({
							"content": [{
								"type": "text",
								"text": text
							}],
							"isError": is_error
						})),
						error: None,
					}
				}
				Err(err) => RpcResponse {
					jsonrpc: "2.0",
					id,
					result: Some(json!({
						"content": [{
							"type": "text",
							"text": format!("ERR {err}")
						}],
						"isError": true
					})),
					error: None,
				},
			}
		}
		other => RpcResponse {
			jsonrpc: "2.0",
			id,
			result: None,
			error: Some(RpcError {
				code: -32601,
				message: format!("Method not found: {other}"),
			}),
		},
	}
}

fn opt_str(args: &Value, key: &str) -> Option<String> {
	args.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn push_unique_base(bases: &mut Vec<PathBuf>, candidate: PathBuf) {
	if !candidate.as_os_str().is_empty() && !bases.contains(&candidate) {
		bases.push(candidate);
	}
}

fn collect_mcp_base_dirs(project_hint: Option<&Path>) -> Vec<PathBuf> {
	let mut bases: Vec<PathBuf> = Vec::new();
	if let Some(proj) = project_hint {
		let proj_dir = if proj.is_file() {
			proj.parent().map(Path::to_path_buf)
		} else if proj.is_dir() {
			Some(proj.to_path_buf())
		} else {
			proj.parent().map(Path::to_path_buf)
		};
		if let Some(dir) = proj_dir {
			push_unique_base(&mut bases, dir);
		}
	}
	if let Some(mcp_root) = get_mcp_workspace_root() {
		push_unique_base(&mut bases, mcp_root);
	}
	if let Ok(env_ws) = std::env::var("POLARIS_WORKSPACE") {
		let trimmed = env_ws.trim();
		if !trimmed.is_empty() {
			let ws_path = PathBuf::from(trimmed);
			if let Some(parent) = ws_path.parent() {
				push_unique_base(&mut bases, parent.to_path_buf());
			}
			push_unique_base(&mut bases, ws_path);
		}
	}
	if let Ok(cwd) = std::env::current_dir() {
		push_unique_base(&mut bases, cwd);
	}
	if let Ok(all) = sessions::get_all() {
		for (_, s) in all {
			if !crate::util::process_exists(s.pid) {
				continue;
			}
			if let Some(proj) = s.project {
				if let Some(proj_dir) = proj.parent() {
					if let Some(ws_dir) = proj_dir.parent() {
						if let Some(repo_root) = ws_dir.parent() {
							push_unique_base(&mut bases, repo_root.to_path_buf());
						}
						push_unique_base(&mut bases, ws_dir.to_path_buf());
					}
					push_unique_base(&mut bases, proj_dir.to_path_buf());
				}
			}
		}
	}
	if let Some(last) = sessions::load_last_daemon() {
		if let Some(ws) = last.workspace {
			if let Some(parent) = ws.parent() {
				push_unique_base(&mut bases, parent.to_path_buf());
			}
			push_unique_base(&mut bases, ws);
		}
		if let Some(proj) = last.project {
			if let Some(parent) = proj.parent() {
				push_unique_base(&mut bases, parent.to_path_buf());
			}
		}
	}
	bases
}

/// Resolves a relative MCP path against the active project directory, MCP workspace
/// root (from `initialize`), `POLARIS_WORKSPACE`, CWD, active daemon sessions, or
/// persisted `~/.polaris/last_daemon.json` so relative paths like `games/DeepCast` or
/// `src/Server/Init.server.luau` work regardless of which directory spawned `polaris mcp`.
/// When `anchor_if_missing` is true, non-existent output targets (e.g. `polaris_bootstrap`,
/// `polaris_pull_instance`, `polaris_snapshot`, `--baseline`) are anchored under the
/// primary workspace/project root instead of leaving them relative to the MCP host's CWD.
fn resolve_mcp_path_in_context(raw: &Path, project_hint: Option<&Path>, anchor_if_missing: bool) -> PathBuf {
	if raw.is_absolute() || raw.exists() {
		return raw.to_path_buf();
	}

	let bases = collect_mcp_base_dirs(project_hint);

	for base in &bases {
		let mut cursor = Some(base.as_path());
		for _depth in 0..=3 {
			let Some(dir) = cursor else {
				break;
			};
			let direct = dir.join(raw);
			if direct.exists() {
				return direct;
			}
			let under_games = dir.join("games").join(raw);
			if under_games.exists() {
				return under_games;
			}
			cursor = dir.parent();
		}
	}

	if anchor_if_missing {
		if let Some(anchor) = bases.into_iter().find(|b| b.is_dir()) {
			return anchor.join(raw);
		}
	}

	raw.to_path_buf()
}

fn resolve_mcp_path(raw: &Path) -> PathBuf {
	resolve_mcp_path_in_context(raw, None, false)
}

fn opt_path(args: &Value, key: &str, default_project: Option<&PathBuf>) -> Option<PathBuf> {
	opt_str(args, key)
		.map(|s| resolve_mcp_path(Path::new(&s)))
		.or_else(|| default_project.cloned())
}

fn opt_u16(args: &Value, key: &str) -> Option<u16> {
	args.get(key)
		.and_then(Value::as_u64)
		.and_then(|n| u16::try_from(n).ok())
}

fn opt_u64(args: &Value, key: &str) -> Option<u64> {
	args.get(key).and_then(Value::as_u64)
}

fn opt_bool(args: &Value, key: &str) -> Option<bool> {
	args.get(key).and_then(Value::as_bool)
}

fn opt_timeout_ms(args: &Value, default_secs: u64) -> u64 {
	if let Some(ms) = args.get("timeoutMs").and_then(Value::as_u64) {
		return ms.clamp(1000, exec::MAX_EXEC_TIMEOUT_MS);
	}
	args.get("timeout")
		.or_else(|| args.get("timeoutSec"))
		.and_then(Value::as_u64)
		.unwrap_or(default_secs)
		.saturating_mul(1000)
		.clamp(1000, exec::MAX_EXEC_TIMEOUT_MS)
}

fn opt_str_list(args: &Value, key: &str) -> Option<Vec<String>> {
	args.get(key)
		.and_then(Value::as_array)
		.map(|arr| arr.iter().filter_map(Value::as_str).map(str::to_owned).collect())
}

fn opt_usize(args: &Value, key: &str) -> Option<usize> {
	args.get(key).and_then(Value::as_u64).map(|n| n as usize)
}

fn find_connected_fallback_target() -> Option<(client_util::TargetSession, Option<PathBuf>)> {
	let all = sessions::get_all().ok()?;
	let mut connected: Vec<(client_util::TargetSession, Option<PathBuf>)> = Vec::new();
	for (id, s) in all {
		if !crate::util::process_exists(s.pid) {
			continue;
		}
		let Some(addr) = s.get_address() else {
			continue;
		};
		let is_multi = s.projects.len() > 1;
		let target = client_util::TargetSession {
			address: addr,
			project_header: if is_multi {
				None
			} else {
				s.project.as_ref().map(|p| p.to_string_lossy().to_string())
			},
			session_id: Some(id),
			pid: Some(s.pid),
		};
		if let Some(st) = client_util::fetch_daemon_status(&target) {
			if !st.clients.is_empty() {
				let resolved_path = st
					.active_project_path
					.as_deref()
					.filter(|p| !p.is_empty())
					.or_else(|| (!st.project_path.is_empty()).then_some(st.project_path.as_str()))
					.map(PathBuf::from)
					.or_else(|| s.project.clone());
				connected.push((target, resolved_path));
			}
		}
	}
	if connected.len() == 1 {
		connected.into_iter().next()
	} else {
		None
	}
}

/// Auto-detects a multi-game `games/` workspace directory (or `POLARIS_WORKSPACE` env var)
/// containing one or more Roblox projects so `polaris_status(autoStart=true)` serves the real
/// workspace with `--scripts-only` instead of falling back to `liveOnly`.
pub(crate) fn detect_workspace_games_dir(hint: Option<&Path>) -> Option<PathBuf> {
	if let Ok(env_ws) = std::env::var("POLARIS_WORKSPACE") {
		let trimmed = env_ws.trim();
		if !trimmed.is_empty() {
			let p = PathBuf::from(trimmed);
			if p.is_dir() && server::router::discover_workspace_projects(&p).is_ok_and(|v| !v.is_empty()) {
				return Some(p);
			}
		}
	}

	let mut roots: Vec<PathBuf> = Vec::new();
	if let Some(h) = hint {
		let resolved_h = resolve_mcp_path(h);
		if resolved_h.is_file() {
			if let Some(parent) = resolved_h.parent() {
				roots.push(parent.to_path_buf());
			}
		} else if resolved_h.is_dir() {
			roots.push(resolved_h);
		}
	}
	if let Some(mcp_root) = get_mcp_workspace_root() {
		if !roots.contains(&mcp_root) {
			roots.push(mcp_root);
		}
	}
	if let Ok(cwd) = std::env::current_dir() {
		if !roots.contains(&cwd) {
			roots.push(cwd);
		}
	}
	if let Some(last) = sessions::load_last_daemon() {
		if let Some(ws) = last.workspace {
			if ws.is_dir()
				&& server::router::discover_workspace_projects(&ws).is_ok_and(|v| !v.is_empty())
				&& !roots.contains(&ws)
			{
				roots.push(ws);
			}
		}
	}

	for root in roots {
		let mut cursor = Some(root.as_path());
		for _depth in 0..=4 {
			let Some(dir) = cursor else {
				break;
			};
			let games_sub = dir.join("games");
			if games_sub.is_dir()
				&& server::router::discover_workspace_projects(&games_sub).is_ok_and(|v| !v.is_empty())
			{
				return Some(games_sub);
			}
			if dir
				.file_name()
				.and_then(|n| n.to_str())
				.is_some_and(|n| n.eq_ignore_ascii_case("games"))
				&& server::router::discover_workspace_projects(dir).is_ok_and(|v| !v.is_empty())
			{
				return Some(dir.to_path_buf());
			}
			cursor = dir.parent();
		}
	}

	None
}

/// Attempts to revive the last real (non-`--live`) daemon saved in
/// `~/.polaris/last_daemon.json` with identical `--workspace` / `--scripts-only` flags.
fn revive_last_daemon() -> Option<Result<client_util::TargetSession>> {
	let cfg = sessions::load_last_daemon()?;
	match cfg.mode.as_str() {
		"workspace" => {
			let ws = cfg.workspace?;
			if !ws.is_dir() {
				return None;
			}
			Some(ensure_workspace_bridge_running(&ws, cfg.scripts_only))
		}
		"project" => {
			let proj = cfg.project?;
			if !proj.exists() {
				return None;
			}
			Some(ensure_project_bridge_running(&proj, cfg.scripts_only))
		}
		_ => None,
	}
}

fn ensure_project_bridge_running(project_path: &Path, scripts_only: bool) -> Result<client_util::TargetSession> {
	ensure_project_bridge_running_with_options(project_path, scripts_only, false)
}

fn ensure_project_bridge_running_with_options(
	project_path: &Path,
	scripts_only: bool,
	no_watch: bool,
) -> Result<client_util::TargetSession> {
	let resolved = project::resolve(project_path.to_path_buf())?;
	if !resolved.exists() {
		anyhow::bail!("Project file not found: {}", resolved.display());
	}

	if let Ok(Some((sid, s))) = sessions::find_for_project(&resolved) {
		if crate::util::process_exists(s.pid) {
			if let Some(addr) = s.get_address() {
				let target = client_util::TargetSession {
					address: addr,
					project_header: Some(resolved.to_string_lossy().to_string()),
					session_id: Some(sid),
					pid: Some(s.pid),
				};
				if client_util::fetch_daemon_status(&target).is_some_and(|st| !st.live_only) {
					return Ok(target);
				}
			}
		}
	}

	Config::load_workspace(resolved.get_parent());
	let config = Config::new();
	let host = config.host.clone();
	let port = server::get_free_port(&host, config.port);
	serve::spawn_detached_serve_with_options(&resolved, Some(&host), Some(port), scripts_only, false, false, no_watch)?;

	let target = client_util::TargetSession {
		address: server::format_address(&host, port),
		project_header: Some(resolved.to_string_lossy().to_string()),
		session_id: None,
		pid: None,
	};

	let deadline = Instant::now() + Duration::from_millis(6500);
	let mut daemon_ready_at: Option<Instant> = None;
	while Instant::now() < deadline {
		if let Some(st) = client_util::fetch_daemon_status(&target) {
			if !st.clients.is_empty() {
				return Ok(target);
			}
			let ready = *daemon_ready_at.get_or_insert_with(Instant::now);
			if ready.elapsed() >= Duration::from_millis(3000) {
				return Ok(target);
			}
		}
		thread::sleep(Duration::from_millis(150));
	}

	if client_util::fetch_daemon_status(&target).is_some() {
		return Ok(target);
	}

	anyhow::bail!(
		"Started Polaris daemon for {} on {}, but it did not respond in time.",
		resolved.display(),
		target.address
	)
}

fn ensure_workspace_bridge_running(workspace_dir: &Path, scripts_only: bool) -> Result<client_util::TargetSession> {
	ensure_workspace_bridge_running_with_options(workspace_dir, scripts_only, false)
}

fn ensure_workspace_bridge_running_with_options(
	workspace_dir: &Path,
	scripts_only: bool,
	no_watch: bool,
) -> Result<client_util::TargetSession> {
	// Reuse an already-running healthy non-live daemon if it already serves projects from this workspace
	let canon_ws = workspace_dir
		.canonicalize()
		.unwrap_or_else(|_| workspace_dir.to_path_buf());
	if let Ok(all) = sessions::get_all() {
		for (id, s) in all {
			if !crate::util::process_exists(s.pid) {
				continue;
			}
			let serves_ws = s
				.projects
				.iter()
				.any(|p| p.canonicalize().unwrap_or_else(|_| p.clone()).starts_with(&canon_ws));
			if !serves_ws {
				continue;
			}
			if let Some(addr) = s.get_address() {
				let target = client_util::TargetSession {
					address: addr,
					project_header: None,
					session_id: Some(id),
					pid: Some(s.pid),
				};
				if client_util::fetch_daemon_status(&target).is_some() {
					return Ok(target);
				}
			}
		}
	}

	let config = Config::new();
	let host = config.host.clone();
	let port = server::get_free_port(&host, config.port);
	serve::spawn_detached_workspace_with_options(
		workspace_dir,
		Some(&host),
		Some(port),
		scripts_only,
		false,
		false,
		no_watch,
	)?;

	let target = client_util::TargetSession {
		address: server::format_address(&host, port),
		project_header: None,
		session_id: Some(String::from("workspace")),
		pid: None,
	};

	let deadline = Instant::now() + Duration::from_millis(6500);
	let mut daemon_ready_at: Option<Instant> = None;
	while Instant::now() < deadline {
		if let Some(st) = client_util::fetch_daemon_status(&target) {
			if !st.clients.is_empty() {
				return Ok(target);
			}
			let ready = *daemon_ready_at.get_or_insert_with(Instant::now);
			if ready.elapsed() >= Duration::from_millis(3500) {
				return Ok(target);
			}
		}
		thread::sleep(Duration::from_millis(150));
	}

	if client_util::fetch_daemon_status(&target).is_some() {
		return Ok(target);
	}

	anyhow::bail!(
		"Started workspace daemon for {} on {}, but it did not respond in time.",
		workspace_dir.display(),
		target.address
	)
}

fn ensure_live_bridge_running() -> Result<client_util::TargetSession> {
	// Reuse an already-running healthy live/project daemon if present
	if let Ok(all) = sessions::get_all() {
		for (id, s) in all {
			if !crate::util::process_exists(s.pid) {
				continue;
			}
			if let Some(addr) = s.get_address() {
				let target = client_util::TargetSession {
					address: addr,
					project_header: s.project.as_ref().map(|p| p.to_string_lossy().to_string()),
					session_id: Some(id),
					pid: Some(s.pid),
				};
				if client_util::fetch_daemon_status(&target).is_some() {
					return Ok(target);
				}
			}
		}
	}

	let config = Config::new();
	let host = config.host.clone();
	let port = server::get_free_port(&host, config.port);
	serve::spawn_detached_live(Some(&host), Some(port), false)?;

	let target = client_util::TargetSession {
		address: server::format_address(&host, port),
		project_header: None,
		session_id: Some(String::from("studio-live")),
		pid: None,
	};

	// Wait up to 6s: first for daemon health, then briefly for Studio auto-connect
	let deadline = Instant::now() + Duration::from_millis(6000);
	let mut daemon_ready_at: Option<Instant> = None;
	while Instant::now() < deadline {
		if let Some(st) = client_util::fetch_daemon_status(&target) {
			if !st.clients.is_empty() {
				return Ok(target);
			}
			let ready = *daemon_ready_at.get_or_insert_with(Instant::now);
			if ready.elapsed() >= Duration::from_millis(3500) {
				return Ok(target);
			}
		}
		thread::sleep(Duration::from_millis(150));
	}

	if client_util::fetch_daemon_status(&target).is_some() {
		return Ok(target);
	}

	anyhow::bail!(
		"Started live Studio bridge on {}, but it did not respond in time.",
		target.address
	)
}

#[allow(clippy::too_many_arguments)]
fn resolve_target_or_autostart_with_options(
	project: Option<PathBuf>,
	session: Option<String>,
	host: Option<String>,
	port: Option<u16>,
	auto_start: bool,
	workspace_override: Option<PathBuf>,
	scripts_only_default: bool,
	default_project: &mut Option<PathBuf>,
) -> Result<client_util::TargetSession> {
	resolve_target_or_autostart_inner(
		project,
		session,
		host,
		port,
		auto_start,
		workspace_override,
		scripts_only_default,
		false,
		default_project,
	)
}

#[allow(clippy::too_many_arguments)]
fn resolve_target_or_autostart_inner(
	project: Option<PathBuf>,
	session: Option<String>,
	host: Option<String>,
	port: Option<u16>,
	auto_start: bool,
	workspace_override: Option<PathBuf>,
	scripts_only_default: bool,
	safe_no_watch: bool,
	default_project: &mut Option<PathBuf>,
) -> Result<client_util::TargetSession> {
	// Fast path: reuse recently resolved daemon target (5s TTL) to avoid per-call disk + HTTP status probes.
	let cacheable = workspace_override.is_none() && session.is_none() && host.is_none() && port.is_none();
	let cache_key = project.clone().or_else(|| default_project.clone());
	if cacheable {
		if let Some(cached) = get_cached_target(cache_key.as_ref()) {
			return Ok(cached);
		}
	}

	// If no explicit target was supplied and no project is latched yet, prefer
	// the single live Studio-connected daemon automatically.
	if project.is_none() && workspace_override.is_none() && session.is_none() && host.is_none() && port.is_none() {
		if let Some((target, proj_path)) = find_connected_fallback_target() {
			if default_project.is_none() {
				if let Some(p) = proj_path {
					if p.exists() {
						*default_project = Some(p);
					}
				}
			}
			store_cached_target(default_project.clone(), &target);
			return Ok(target);
		}
	}

	// Explicit workspace directory passed (e.g. `polaris_status(workspace="games")`)
	if let Some(ref raw_ws) = workspace_override {
		let ws_dir = resolve_mcp_path(raw_ws);
		if auto_start && ws_dir.is_dir() {
			return ensure_workspace_bridge_running_with_options(&ws_dir, scripts_only_default, safe_no_watch);
		}
	}

	let resolved_raw_project = project.as_ref().map(|p| resolve_mcp_path(p));
	let project_path = client_util::resolve_optional_project(resolved_raw_project.clone());

	// When the caller explicitly names a project (e.g. `project="games/DeepCast"`):
	// 1. Prefer a running non-live daemon serving that project.
	// 2. Otherwise, if a `--live` bridge is already connected to Studio, reuse it directly
	//    with `X-Polaris-Project` (supported natively by `resolve_for_project_sync`).
	// 3. Otherwise auto-start with `--no-initial-push` (and `--no-watch` for safe pull).
	if let Some(ref explicit_proj) = project_path.clone().or(resolved_raw_project.clone()) {
		if session.is_none() && host.is_none() && port.is_none() {
			if let Ok(Some((sid, s))) = sessions::find_for_project(explicit_proj) {
				if crate::util::process_exists(s.pid) {
					if let Some(addr) = s.get_address() {
						let target = client_util::TargetSession {
							address: addr,
							project_header: Some(explicit_proj.to_string_lossy().to_string()),
							session_id: Some(sid),
							pid: Some(s.pid),
						};
						if client_util::fetch_daemon_status(&target).is_some_and(|st| !st.live_only) {
							if default_project.is_none() && explicit_proj.exists() {
								*default_project = Some(explicit_proj.clone());
							}
							store_cached_target(cache_key, &target);
							return Ok(target);
						}
					}
				}
			}

			// Reuse an already-connected `--live` bridge with explicit `X-Polaris-Project`
			if let Some((mut live_target, _)) = find_connected_fallback_target() {
				if client_util::fetch_daemon_status(&live_target).is_some_and(|st| st.live_only) {
					live_target.project_header = Some(explicit_proj.to_string_lossy().to_string());
					if default_project.is_none() && explicit_proj.exists() {
						*default_project = Some(explicit_proj.clone());
					}
					store_cached_target(cache_key, &live_target);
					return Ok(live_target);
				}
			}

			if auto_start && explicit_proj.exists() {
				// If the requested project lives inside a `games/` workspace (e.g. `games/DeepCast`),
				// start the shared workspace daemon `--workspace games --scripts-only --no-initial-push`!
				if let Some(games_dir) = detect_workspace_games_dir(Some(explicit_proj)) {
					let mut target = ensure_workspace_bridge_running_with_options(
						&games_dir,
						scripts_only_default,
						safe_no_watch,
					)?;
					target.project_header = Some(explicit_proj.to_string_lossy().to_string());
					*default_project = Some(explicit_proj.clone());
					return Ok(target);
				}

				let target =
					ensure_project_bridge_running_with_options(explicit_proj, scripts_only_default, safe_no_watch)?;
				*default_project = Some(explicit_proj.clone());
				return Ok(target);
			}
		}
	}

	match client_util::resolve_target(project_path.as_deref(), session.clone(), host.clone(), port) {
		Ok(target) => {
			if cacheable {
				store_cached_target(cache_key, &target);
			}
			Ok(target)
		}
		Err(err) => {
			if auto_start && session.is_none() && host.is_none() && port.is_none() {
				// For safe `polaris_pull` autoStart, never revive an old watching daemon before pull;
				// spawn `--no-initial-push --no-watch` (or `--live`).
				if !safe_no_watch {
					if let Some(Ok(target)) = revive_last_daemon() {
						return Ok(target);
					}
				}
				if let Some(games_dir) =
					detect_workspace_games_dir(resolved_raw_project.as_deref().or(default_project.as_deref()))
				{
					return ensure_workspace_bridge_running_with_options(
						&games_dir,
						scripts_only_default,
						safe_no_watch,
					);
				}
				return ensure_live_bridge_running();
			}
			Err(err)
		}
	}
}

fn resolve_target_or_autostart(
	project: Option<PathBuf>,
	session: Option<String>,
	host: Option<String>,
	port: Option<u16>,
	auto_start: bool,
	default_project: &mut Option<PathBuf>,
) -> Result<client_util::TargetSession> {
	resolve_target_or_autostart_inner(
		project,
		session,
		host,
		port,
		auto_start,
		None,
		true,
		false,
		default_project,
	)
}

fn resolve_target_or_autostart_safe_pull(
	project: Option<PathBuf>,
	session: Option<String>,
	host: Option<String>,
	port: Option<u16>,
	auto_start: bool,
	default_project: &mut Option<PathBuf>,
) -> Result<client_util::TargetSession> {
	resolve_target_or_autostart_inner(
		project,
		session,
		host,
		port,
		auto_start,
		None,
		true,
		true,
		default_project,
	)
}

fn format_error_with_hints(val: &Value) -> String {
	let err = val.get("error").and_then(Value::as_str).unwrap_or("Operation failed");
	let mut lines = vec![format!("ERR {err}")];
	if let Some(code) = val.get("errorCode").and_then(Value::as_str) {
		lines[0] = format!("ERR [{code}] {err}");
	}
	if let Some(last) = val.get("lastValidPath").and_then(Value::as_str) {
		if let Some(closest) = val.get("closestChildren").and_then(Value::as_array) {
			let names: Vec<&str> = closest.iter().filter_map(Value::as_str).collect();
			if !names.is_empty() {
				lines.push(format!("lastValid: {last} | closest: {}", names.join(", ")));
			} else {
				lines.push(format!("lastValid: {last}"));
			}
		} else {
			lines.push(format!("lastValid: {last}"));
		}
	}
	lines.join("\n")
}

fn compact_status_text(report: &status::StatusReport) -> Value {
	let daemon = if report.daemon_healthy {
		"healthy"
	} else if report.daemon_running {
		"unresponsive"
	} else {
		"stopped"
	};
	let studio = if report.studio_connected {
		"connected"
	} else {
		"disconnected"
	};
	let mut head = vec![
		if report.ok { "OK" } else { "ERR" }.to_string(),
		format!("daemon={daemon}"),
		format!("studio={studio}({})", report.mode),
	];
	if let Some(name) = report.active_project.as_deref().or(report.project_name.as_deref()) {
		if report.multi_project {
			head.push(format!("activeProject={name} (ws:{})", report.route_count));
		} else {
			head.push(format!("proj={name}"));
		}
	} else if report.multi_project {
		head.push(format!("workspace({} projects)", report.route_count));
	}
	if let Some(ref addr) = report.address {
		head.push(addr.clone());
	}
	if let Some(id) = report.place_id {
		head.push(format!("place={id}({})", report.place_match));
	}
	if report.team_create {
		head.push("teamCreate".into());
	}
	if report.live_only {
		head.push("liveOnly".into());
	} else if report.scripts_only {
		head.push("scriptsOnly".into());
	}
	if report.unsynced_changes > 0 {
		head.push(format!("unsynced={}", report.unsynced_changes));
	}
	if report.pending_playtest_changes > 0 {
		head.push(format!("pendingPlaytest={}", report.pending_playtest_changes));
	}

	let mut lines = vec![head.join(" | ")];
	if report.place_id_mismatch {
		lines.push(format!("MISMATCH boundPlaceIds={:?}", report.bound_place_ids));
	}
	if let Some(ref pending) = report.pending_consent {
		lines.push(format!("pendingConsent: {} - {}", pending.kind, pending.message));
	}
	for err in &report.validation_errors {
		lines.push(format!(
			"syntax: {}:{}:{} {}",
			err.file.as_deref().unwrap_or("<script>"),
			err.line,
			err.column,
			err.message
		));
	}
	for w in &report.warnings {
		lines.push(format!("warn: {w}"));
	}
	if report.workspace_clients.len() > 1 {
		let items: Vec<String> = report
			.workspace_clients
			.iter()
			.map(|wc| {
				let pid = wc.place_id.map(|id| format!(" place={id}")).unwrap_or_default();
				format!("{}({}{pid})", wc.project, wc.studio_mode)
			})
			.collect();
		lines.push(format!("workspaceClients: {}", items.join(", ")));
	}
	Value::String(lines.join("\n"))
}

fn cap_diff_response(mut val: Value, summary_only: bool, max_items: usize) -> Value {
	if !val.get("ok").and_then(Value::as_bool).unwrap_or(false) {
		return val;
	}
	let add_len = val.get("additions").and_then(Value::as_array).map_or(0, Vec::len);
	let upd_len = val.get("updates").and_then(Value::as_array).map_or(0, Vec::len);
	let rem_len = val.get("removals").and_then(Value::as_array).map_or(0, Vec::len);
	let mut truncated = false;

	if let Some(obj) = val.as_object_mut() {
		obj.insert(
			"totals".into(),
			json!({ "additions": add_len, "updates": upd_len, "removals": rem_len }),
		);
		if summary_only {
			obj.remove("additions");
			obj.remove("updates");
			obj.remove("removals");
		} else {
			for key in ["additions", "updates", "removals", "changes"] {
				if let Some(arr) = obj.get_mut(key).and_then(Value::as_array_mut) {
					if arr.len() > max_items {
						arr.truncate(max_items);
						truncated = true;
					}
				}
			}
		}
		if truncated {
			obj.insert("truncated".into(), json!(true));
		}
	}
	val
}

fn compact_diff_text(val: Value, summary_only: bool, max_items: usize) -> Value {
	if !val.get("ok").and_then(Value::as_bool).unwrap_or(false) {
		return Value::String(format_error_with_hints(&val));
	}
	let capped = cap_diff_response(val, summary_only, max_items);
	let a = capped["totals"]["additions"].as_u64().unwrap_or(0);
	let u = capped["totals"]["updates"].as_u64().unwrap_or(0);
	let r = capped["totals"]["removals"].as_u64().unwrap_or(0);
	let mut lines = vec![format!(
		"diff +{a} ~{u} -{r}{}",
		if capped.get("truncated").and_then(Value::as_bool).unwrap_or(false) {
			" (truncated)"
		} else {
			""
		}
	)];
	if !summary_only {
		if let Some(adds) = capped.get("additions").and_then(Value::as_array) {
			for item in adds {
				let path = item
					.get("path")
					.or_else(|| item.get("name"))
					.and_then(Value::as_str)
					.unwrap_or("?");
				let cls = item.get("className").and_then(Value::as_str).unwrap_or("");
				if cls.is_empty() {
					lines.push(format!("+ {path}"));
				} else {
					lines.push(format!("+ {path} [{cls}]"));
				}
			}
		}
		if let Some(upds) = capped.get("updates").and_then(Value::as_array) {
			for item in upds {
				let path = item
					.get("path")
					.or_else(|| item.get("name"))
					.and_then(Value::as_str)
					.unwrap_or("?");
				let props: Vec<&str> = item
					.get("properties")
					.and_then(Value::as_array)
					.map(|arr| arr.iter().filter_map(Value::as_str).collect())
					.unwrap_or_default();
				if props.is_empty() {
					lines.push(format!("~ {path}"));
				} else {
					lines.push(format!("~ {path} ({})", props.join(",")));
				}
			}
		}
		if let Some(rems) = capped.get("removals").and_then(Value::as_array) {
			for item in rems {
				let path = item
					.get("path")
					.or_else(|| item.get("name"))
					.and_then(Value::as_str)
					.or_else(|| item.as_str())
					.unwrap_or("?");
				lines.push(format!("- {path}"));
			}
		}
	}
	if let Some(drift) = capped.get("visualDrift").and_then(Value::as_array) {
		if !drift.is_empty() {
			lines.push(format!("# visualDrift ({})", drift.len()));
			for d in drift.iter().take(20) {
				let cat = d.get("category").and_then(Value::as_str).unwrap_or("visual");
				let path = d.get("path").and_then(Value::as_str).unwrap_or("?");
				let prop = d.get("property").and_then(Value::as_str).unwrap_or("?");
				lines.push(format!("  [{cat}] {path}.{prop}: {} -> {}", d["before"], d["after"]));
			}
		}
	}
	if let Some(vs) = capped.get("visualSummary") {
		let guis = vs.get("screenGuis").and_then(Value::as_array);
		let gui_cnt = guis.map_or(0, Vec::len);
		let cols = vs
			.get("displayOrderCollisions")
			.and_then(Value::as_array)
			.map_or(0, Vec::len);
		let sa_cnt = vs.get("surfaceAppearanceCount").and_then(Value::as_u64).unwrap_or(0);
		let empty_sa = vs.get("emptyColorMaps").and_then(Value::as_array).map_or(0, Vec::len);
		let clock = vs
			.get("lighting")
			.and_then(|l| l.get("ClockTime"))
			.and_then(Value::as_f64)
			.map(|c| format!("{c:.1}"))
			.unwrap_or_else(|| String::from("?"));
		let tech = vs
			.get("lighting")
			.and_then(|l| l.get("Technology"))
			.and_then(Value::as_str)
			.unwrap_or("?");
		let bright = vs
			.get("lighting")
			.and_then(|l| l.get("Brightness"))
			.and_then(Value::as_f64)
			.map(|b| format!("{b:.2}"))
			.unwrap_or_else(|| String::from("?"));
		lines.push(format!(
			"# visual: ScreenGuis={gui_cnt} (orderCollisions={cols}) | Lighting(clock={clock}, bright={bright}, tech={tech}) | SurfaceAppearances={sa_cnt} (emptyColorMap={empty_sa})"
		));
		if let Some(arr) = guis {
			if !arr.is_empty() && !summary_only {
				let compact_guis: Vec<String> = arr
					.iter()
					.take(15)
					.map(|g| {
						let name = g.get("name").and_then(Value::as_str).unwrap_or("?");
						let order = g.get("displayOrder").and_then(Value::as_i64).unwrap_or(0);
						let en = if g.get("enabled").and_then(Value::as_bool).unwrap_or(true) {
							""
						} else {
							",off"
						};
						format!("{name}(order={order}{en})")
					})
					.collect();
				lines.push(format!("  UI: {}", compact_guis.join(", ")));
			}
		}
		if let Some(collisions) = vs.get("displayOrderCollisions").and_then(Value::as_array) {
			for col in collisions {
				let order = col.get("displayOrder").and_then(Value::as_i64).unwrap_or(0);
				let names: Vec<&str> = col
					.get("screenGuis")
					.and_then(Value::as_array)
					.map(|a| a.iter().filter_map(Value::as_str).collect())
					.unwrap_or_default();
				if !names.is_empty() {
					lines.push(format!("  WARN DisplayOrder={order} collision: {}", names.join(", ")));
				}
			}
		}
	}
	Value::String(lines.join("\n"))
}

fn cap_exec_response(mut val: Value, max_logs: usize, max_chars: usize) -> Value {
	if let Some(obj) = val.as_object_mut() {
		let mut dropped_logs = 0usize;
		let mut remove_empty_logs = false;
		if let Some(logs) = obj.get_mut("logs").and_then(Value::as_array_mut) {
			let total = logs.len();
			if total > max_logs {
				dropped_logs = total - max_logs;
				logs.drain(0..dropped_logs);
			}
			remove_empty_logs = logs.is_empty();
		}
		if dropped_logs > 0 {
			obj.insert("logsTruncated".into(), json!(dropped_logs));
		}
		if remove_empty_logs {
			obj.remove("logs");
		}
		if let Some(res) = obj.get("result") {
			let encoded = serde_json::to_string(res).unwrap_or_default();
			if encoded.len() > max_chars {
				let mut end = max_chars;
				while end > 0 && !encoded.is_char_boundary(end) {
					end -= 1;
				}
				let preview = format!("{}... <truncated {} bytes>", &encoded[..end], encoded.len() - end);
				obj.insert("result".into(), Value::String(preview));
				obj.insert("resultTruncated".into(), json!(true));
			}
		}
		obj.remove("requestId");
	}
	val
}

fn format_vec3_compact(v: &Value) -> Option<String> {
	let x = v.get("x").and_then(Value::as_f64)?;
	let y = v.get("y").and_then(Value::as_f64)?;
	let z = v.get("z").and_then(Value::as_f64)?;
	Some(format!("{x:.1},{y:.1},{z:.1}"))
}

fn render_tree_lines(node: &Value, indent: usize, out: &mut Vec<String>) {
	let name = node.get("name").and_then(Value::as_str).unwrap_or("?");
	let class = node.get("class").and_then(Value::as_str).unwrap_or("?");
	let child_count = node.get("childCount").and_then(Value::as_u64).unwrap_or(0);
	let repeat = node.get("repeatCount").and_then(Value::as_u64).unwrap_or(1);
	let pad = "  ".repeat(indent);
	let mut line = if child_count > 0 {
		format!("{pad}{name} [{class}] ({child_count})")
	} else {
		format!("{pad}{name} [{class}]")
	};
	if repeat > 1 {
		line.push_str(&format!(" x{repeat}"));
	}
	if let Some(pos) = node.get("pos").and_then(format_vec3_compact) {
		line.push_str(&format!(" @({pos})"));
	}
	if let Some(size) = node.get("size").and_then(format_vec3_compact) {
		line.push_str(&format!(" [{size}]"));
	}
	out.push(line);
	if let Some(children) = node.get("children").and_then(Value::as_array) {
		// Fold identical leaf siblings (name + class, no children, no spatial pos/size)
		// so even older Studio plugins never spam repetitive Part/Tree/Attachment lines.
		let mut leaf_order: Vec<Option<usize>> = Vec::with_capacity(children.len());
		let mut folded_counts: Vec<u64> = vec![0; children.len()];
		let mut seen_leaf: std::collections::HashMap<(&str, &str, u64), usize> = std::collections::HashMap::new();
		for (i, child) in children.iter().enumerate() {
			let has_sub = child
				.get("children")
				.and_then(Value::as_array)
				.is_some_and(|a| !a.is_empty());
			let has_spatial = child.get("pos").is_some() || child.get("size").is_some();
			let c_repeat = child.get("repeatCount").and_then(Value::as_u64).unwrap_or(1);
			if !has_sub && !has_spatial {
				let c_name = child.get("name").and_then(Value::as_str).unwrap_or("?");
				let c_class = child.get("class").and_then(Value::as_str).unwrap_or("?");
				let c_kids = child.get("childCount").and_then(Value::as_u64).unwrap_or(0);
				let key = (c_name, c_class, c_kids);
				if let Some(&first_idx) = seen_leaf.get(&key) {
					folded_counts[first_idx] += c_repeat;
					leaf_order.push(None);
				} else {
					seen_leaf.insert(key, i);
					folded_counts[i] = c_repeat;
					leaf_order.push(Some(i));
				}
			} else {
				folded_counts[i] = c_repeat;
				leaf_order.push(Some(i));
			}
		}

		for slot in leaf_order.into_iter().flatten() {
			let child = &children[slot];
			let total_rep = folded_counts[slot];
			if total_rep > child.get("repeatCount").and_then(Value::as_u64).unwrap_or(1) {
				let mut cloned = child.clone();
				if let Some(obj) = cloned.as_object_mut() {
					obj.insert("repeatCount".into(), json!(total_rep));
				}
				render_tree_lines(&cloned, indent + 1, out);
			} else {
				render_tree_lines(child, indent + 1, out);
			}
		}
	}
	if let Some(omitted) = node.get("omittedChildren").and_then(Value::as_u64).filter(|&n| n > 0) {
		let child_pad = "  ".repeat(indent + 1);
		let mut summary = String::new();
		if let Some(map) = node.get("omittedSummary").and_then(Value::as_object) {
			let mut pairs: Vec<(&str, u64)> = map
				.iter()
				.filter_map(|(k, v)| v.as_u64().map(|n| (k.as_str(), n)))
				.collect();
			pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
			let parts: Vec<String> = pairs.into_iter().take(5).map(|(k, n)| format!("{n} {k}")).collect();
			if !parts.is_empty() {
				summary = format!(" ({})", parts.join(", "));
			}
		}
		out.push(format!("{child_pad}... +{omitted} more{summary}"));
	}
}

pub(crate) fn compact_tree_response(val: Value) -> Value {
	if !val.get("ok").and_then(Value::as_bool).unwrap_or(false) {
		return Value::String(format_error_with_hints(&val));
	}
	let path = val.get("path").and_then(Value::as_str).unwrap_or("game");
	let nodes = val.get("nodeCount").and_then(Value::as_u64).unwrap_or(0);
	let trunc = if val.get("truncated").and_then(Value::as_bool).unwrap_or(false) {
		" truncated"
	} else {
		""
	};
	let mut lines = vec![format!("# {path} ({nodes} nodes{trunc})")];
	if let Some(tree) = val.get("tree") {
		render_tree_lines(tree, 0, &mut lines);
	}
	if let Some(spawns) = val.get("spawnLocations").and_then(Value::as_array) {
		let total = val
			.get("spawnLocationsTotal")
			.and_then(Value::as_u64)
			.unwrap_or(spawns.len() as u64);
		if total > 0 {
			lines.push(format!("# SpawnLocations ({total})"));
			for s in spawns.iter().take(12) {
				let spath = s.get("path").and_then(Value::as_str).unwrap_or("?");
				let pos = s.get("pos").and_then(format_vec3_compact).unwrap_or_default();
				let size = s.get("size").and_then(format_vec3_compact).unwrap_or_default();
				lines.push(format!("  {spath} @({pos}) [{size}]"));
			}
			if total > 12 {
				lines.push(format!("  ... +{} more spawns", total - 12));
			}
		}
	}
	if let Some(prompts) = val.get("proximityPrompts").and_then(Value::as_array) {
		let total = val
			.get("proximityPromptsTotal")
			.and_then(Value::as_u64)
			.unwrap_or(prompts.len() as u64);
		if total > 0 {
			lines.push(format!("# ProximityPrompts ({total})"));
			for p in prompts.iter().take(15) {
				let ppath = p.get("path").and_then(Value::as_str).unwrap_or("?");
				let action = p.get("actionText").and_then(Value::as_str).unwrap_or("");
				let pos = p
					.get("pos")
					.and_then(format_vec3_compact)
					.map(|s| format!(" @({s})"))
					.unwrap_or_default();
				lines.push(format!("  {ppath} \"{action}\"{pos}"));
			}
			if total > 15 {
				lines.push(format!("  ... +{} more prompts", total - 15));
			}
		}
	}
	if let Some(lighting) = val.get("lighting") {
		let ct = lighting.get("clockTime").and_then(Value::as_f64).unwrap_or(0.0);
		let br = lighting.get("brightness").and_then(Value::as_f64).unwrap_or(0.0);
		let tech = lighting.get("technology").and_then(Value::as_str).unwrap_or("?");
		lines.push(format!("# Lighting clock={ct} brightness={br} tech={tech}"));
	}
	Value::String(lines.join("\n"))
}

fn render_single_inspect(item: &Value, out: &mut Vec<String>) {
	if !item.get("ok").and_then(Value::as_bool).unwrap_or(false) {
		out.push(format_error_with_hints(item));
		return;
	}
	let full = item.get("fullName").and_then(Value::as_str).unwrap_or("?");
	let cls = item.get("className").and_then(Value::as_str).unwrap_or("?");
	let kids = item.get("childCount").and_then(Value::as_u64).unwrap_or(0);
	let mut head = format!("{full} [{cls}] ({kids} kids)");
	if let Some(lc) = item.get("lineCount").and_then(Value::as_u64) {
		head.push_str(&format!(" ({lc} lines)"));
	}
	if let Some(local) = item.get("localFile").and_then(Value::as_str) {
		head.push_str(&format!(" -> {local}"));
	}
	out.push(head);

	if let Some(props) = item.get("properties").and_then(Value::as_object) {
		if !props.is_empty() {
			let mut pairs: Vec<String> = props
				.iter()
				.map(|(k, v)| match v {
					Value::String(s) => format!("{k}={s}"),
					other => format!("{k}={other}"),
				})
				.collect();
			pairs.sort();
			out.push(format!("  {}", pairs.join(" | ")));
		}
	}
	if let Some(attrs) = item.get("attributes").and_then(Value::as_object) {
		if !attrs.is_empty() {
			let mut pairs: Vec<String> = attrs
				.iter()
				.map(|(k, v)| match v {
					Value::String(s) => format!("{k}={s}"),
					other => format!("{k}={other}"),
				})
				.collect();
			pairs.sort();
			out.push(format!("  attrs: {}", pairs.join(", ")));
		}
	}
	if let Some(tags) = item.get("tags").and_then(Value::as_array) {
		let list: Vec<&str> = tags.iter().filter_map(Value::as_str).collect();
		if !list.is_empty() {
			out.push(format!("  tags: {}", list.join(", ")));
		}
	}
	if let Some(children) = item.get("children").and_then(Value::as_array) {
		let list: Vec<&str> = children.iter().filter_map(Value::as_str).collect();
		if !list.is_empty() {
			let extra = item
				.get("childrenTruncated")
				.and_then(Value::as_u64)
				.map(|n| format!(" (+{n} more)"))
				.unwrap_or_default();
			out.push(format!("  children: {}{extra}", list.join(", ")));
		}
	}
	if let Some(src) = item.get("source").and_then(Value::as_str) {
		let s = item.get("startLine").and_then(Value::as_u64).unwrap_or(1);
		let e = item.get("endLine").and_then(Value::as_u64).unwrap_or(s);
		let trunc = if item.get("truncated").and_then(Value::as_bool).unwrap_or(false) {
			" truncated"
		} else {
			""
		};
		out.push(format!("--- L{s}-L{e}{trunc} ---\n{src}"));
	}
}

fn compact_inspect_response(val: Value) -> Value {
	let mut lines = Vec::new();
	if let Some(items) = val.get("items").and_then(Value::as_array) {
		for item in items {
			render_single_inspect(item, &mut lines);
		}
	} else {
		render_single_inspect(&val, &mut lines);
	}
	Value::String(lines.join("\n"))
}

fn sanitize_logs_payload(val: &mut Value) {
	if let Some(logs) = val.get_mut("logs").and_then(Value::as_array_mut) {
		for entry in logs {
			if let Some(obj) = entry.as_object_mut() {
				for field in ["msg", "message", "stack"] {
					if let Some(raw) = obj.get(field).and_then(Value::as_str) {
						let capped = crate::core::truncate_log_line(raw, crate::core::MAX_LOG_LINE_CHARS);
						if capped.len() != raw.len() {
							obj.insert(field.to_owned(), Value::String(capped));
						}
					}
				}
			}
		}
	}
}

fn compact_logs_response(mut val: Value) -> Value {
	if !val.get("ok").and_then(Value::as_bool).unwrap_or(false) {
		return Value::String(format_error_with_hints(&val));
	}
	sanitize_logs_payload(&mut val);
	let mut lines = Vec::new();
	if let Some(logs) = val.get("logs").and_then(Value::as_array) {
		for entry in logs {
			let lvl = entry.get("level").and_then(Value::as_str).unwrap_or("output");
			let role = entry.get("role").and_then(Value::as_str);
			let msg = entry.get("msg").and_then(Value::as_str).unwrap_or("");
			let count = entry.get("count").and_then(Value::as_u64).unwrap_or(1);
			let file = entry.get("file").and_then(Value::as_str);
			let stack = entry.get("stack").and_then(Value::as_str);
			let tag = match role {
				Some(r) if !r.is_empty() => format!("{r}:{lvl}"),
				_ => lvl.to_string(),
			};
			let mut line = if count > 1 {
				format!("[{tag} x{count}] {msg}")
			} else {
				format!("[{tag}] {msg}")
			};
			if let Some(f) = file {
				line.push_str(&format!(" -> {f}"));
			}
			lines.push(crate::core::truncate_log_line(&line, COMPACT_LOG_LINE_CHARS));
			if let Some(ctx) = entry.get("context").and_then(Value::as_array) {
				for c in ctx {
					if let Some(s) = c.as_str() {
						lines.push(crate::core::truncate_log_line(
							&format!("    {s}"),
							COMPACT_LOG_LINE_CHARS,
						));
					}
				}
			}
			if let Some(st) = stack {
				if !st.is_empty() {
					lines.push(crate::core::truncate_log_line(
						&format!("  stack: {st}"),
						COMPACT_LOG_LINE_CHARS,
					));
				}
			}
		}
	}
	let matched = val
		.get("totalMatched")
		.and_then(Value::as_u64)
		.unwrap_or(lines.len() as u64);
	let src = val
		.get("source")
		.and_then(Value::as_str)
		.map(|s| format!(" source={s}"))
		.unwrap_or_default();
	let trunc = if val.get("truncated").and_then(Value::as_bool).unwrap_or(false) {
		" truncated"
	} else {
		""
	};
	if lines.is_empty() {
		return Value::String(format!("OK 0 logs{src}"));
	}
	let mut out = vec![format!("# logs ({matched} matched{src}{trunc})")];
	out.extend(lines);
	Value::String(out.join("\n"))
}

fn compact_search_response(val: Value) -> Value {
	if !val.get("ok").and_then(Value::as_bool).unwrap_or(false) {
		return Value::String(format_error_with_hints(&val));
	}
	let mut lines = Vec::new();
	if let Some(matches) = val.get("matches").and_then(Value::as_array) {
		for item in matches {
			let path = item.get("path").and_then(Value::as_str).unwrap_or("?");
			let class = item.get("class").and_then(Value::as_str).unwrap_or("?");
			if let Some(hits) = item.get("hits").and_then(Value::as_array) {
				let hit_str: Vec<String> = hits
					.iter()
					.map(|h| {
						let line = h.get("line").and_then(Value::as_u64).unwrap_or(0);
						let text = h.get("text").and_then(Value::as_str).unwrap_or("");
						format!("L{line}: {text}")
					})
					.collect();
				lines.push(format!("{path} [{class}] | {}", hit_str.join(" ; ")));
			} else {
				lines.push(format!("{path} [{class}]"));
			}
		}
	}
	let count = val.get("count").and_then(Value::as_u64).unwrap_or(lines.len() as u64);
	let trunc = if val.get("truncated").and_then(Value::as_bool).unwrap_or(false) {
		" truncated"
	} else {
		""
	};
	if lines.is_empty() {
		return Value::String("OK 0 matches".into());
	}
	let mut out = vec![format!("# search ({count} matches{trunc})")];
	out.extend(lines);
	Value::String(out.join("\n"))
}

fn append_recent_errors(val: &Value, lines: &mut Vec<String>) {
	if let Some(errs) = val.get("recentErrors").and_then(Value::as_array) {
		for e in errs {
			let msg = e.get("msg").and_then(Value::as_str).unwrap_or("");
			let cnt = e.get("count").and_then(Value::as_u64).unwrap_or(1);
			let file = e.get("file").and_then(Value::as_str);
			let stack = e.get("stack").and_then(Value::as_str);
			let suffix = file.map(|f| format!(" -> {f}")).unwrap_or_default();
			if cnt > 1 {
				lines.push(format!("studioErr [x{cnt}]: {msg}{suffix}"));
			} else if !msg.is_empty() {
				lines.push(format!("studioErr: {msg}{suffix}"));
			}
			if let Some(st) = stack {
				if !st.is_empty() {
					lines.push(format!("  stack: {st}"));
				}
			}
		}
	}
}

fn compact_push_response(val: Value) -> Value {
	let ok = val.get("ok").and_then(Value::as_bool).unwrap_or(false);
	let mut parts = vec![if ok { "OK push" } else { "ERR push" }.to_string()];
	let a = val.get("additions").and_then(Value::as_u64).unwrap_or(0);
	let u = val.get("updates").and_then(Value::as_u64).unwrap_or(0);
	let r = val.get("removals").and_then(Value::as_u64).unwrap_or(0);
	if a > 0 || u > 0 || r > 0 {
		parts.push(format!("+{a} ~{u} -{r}"));
	}
	if let Some(c) = val.get("checkedScripts").and_then(Value::as_u64).filter(|&n| n > 0) {
		parts.push(format!("verified={c}"));
	}
	if val.get("dryRun").and_then(Value::as_bool) == Some(true) {
		parts.push("dryRun".into());
	}
	let mut lines = vec![parts.join(" | ")];
	if let Some(err) = val.get("error").and_then(Value::as_str) {
		lines.push(format!("error: {err}"));
	}
	if let Some(errs) = val.get("validationErrors").and_then(Value::as_array) {
		for e in errs {
			lines.push(format!(
				"syntax: {}:{}:{} {}",
				e.get("file").and_then(Value::as_str).unwrap_or("?"),
				e.get("line").and_then(Value::as_u64).unwrap_or(0),
				e.get("column").and_then(Value::as_u64).unwrap_or(0),
				e.get("message").and_then(Value::as_str).unwrap_or("")
			));
		}
	}
	if let Some(errs) = val.get("compileErrors").and_then(Value::as_array) {
		for e in errs {
			lines.push(format!(
				"compile: {}:{} {}",
				e.get("file").and_then(Value::as_str).unwrap_or("?"),
				e.get("line").and_then(Value::as_u64).unwrap_or(0),
				e.get("msg").and_then(Value::as_str).unwrap_or("")
			));
		}
	}
	if let Some(drifted) = val.get("driftedScripts").and_then(Value::as_array) {
		for d in drifted {
			lines.push(format!(
				"drift: {} [{}] ({})",
				d.get("file").and_then(Value::as_str).unwrap_or("?"),
				d.get("instancePath").and_then(Value::as_str).unwrap_or("?"),
				d.get("reason").and_then(Value::as_str).unwrap_or("remote drift")
			));
		}
	}
	if let Some(mism) = val.get("mismatched").and_then(Value::as_array) {
		for m in mism {
			lines.push(format!(
				"mismatch: {} ({})",
				m.get("file").and_then(Value::as_str).unwrap_or("?"),
				m.get("reason").and_then(Value::as_str).unwrap_or("hash mismatch")
			));
		}
	}
	append_recent_errors(&val, &mut lines);
	Value::String(lines.join("\n"))
}

fn compact_sync_files_response(val: Value) -> Value {
	let ok = val.get("ok").and_then(Value::as_bool).unwrap_or(false);
	let synced = val.get("synced").and_then(Value::as_u64).unwrap_or(0);
	let failed = val.get("failed").and_then(Value::as_u64).unwrap_or(0);
	let ack = val.get("acknowledged").and_then(Value::as_bool).unwrap_or(false);
	let mut head = if ok {
		format!("OK synced={synced} ack={ack}")
	} else {
		format!("ERR synced={synced} failed={failed} ack={ack}")
	};
	if val.get("drift").and_then(Value::as_bool) == Some(true) {
		head.push_str(" DRIFT");
	}
	if let Some(code) = val.get("errorCode").and_then(Value::as_str) {
		head.push_str(&format!(" [{code}]"));
	}
	let mut lines = vec![head];
	if let Some(err) = val.get("error").and_then(Value::as_str) {
		lines.push(format!("error: {err}"));
	}
	if let Some(drifted) = val.get("driftedScripts").and_then(Value::as_array) {
		for d in drifted.iter().take(12) {
			let f = d.get("file").and_then(Value::as_str).unwrap_or("?");
			let r = d.get("reason").and_then(Value::as_str).unwrap_or("drifted");
			lines.push(format!("drift: {f} ({r})"));
		}
		if drifted.len() > 12 {
			lines.push(format!("  ... +{} more drifted scripts", drifted.len() - 12));
		}
	}
	if let Some(results) = val.get("results").and_then(Value::as_array) {
		for item in results {
			if !item.get("ok").and_then(Value::as_bool).unwrap_or(false) {
				let f = item.get("file").and_then(Value::as_str).unwrap_or("?");
				let e = item.get("error").and_then(Value::as_str).unwrap_or("failed");
				lines.push(format!("fail: {f} - {e}"));
			}
		}
	}
	if let Some(errs) = val.get("validationErrors").and_then(Value::as_array) {
		for e in errs {
			lines.push(format!(
				"syntax: {}:{}:{} {}",
				e.get("file").and_then(Value::as_str).unwrap_or("?"),
				e.get("line").and_then(Value::as_u64).unwrap_or(0),
				e.get("column").and_then(Value::as_u64).unwrap_or(0),
				e.get("message").and_then(Value::as_str).unwrap_or("")
			));
		}
	}
	if let Some(errs) = val.get("compileErrors").and_then(Value::as_array) {
		for e in errs {
			lines.push(format!(
				"compile: {}:{} {}",
				e.get("file").and_then(Value::as_str).unwrap_or("?"),
				e.get("line").and_then(Value::as_u64).unwrap_or(0),
				e.get("msg").and_then(Value::as_str).unwrap_or("")
			));
		}
	}
	append_recent_errors(&val, &mut lines);
	Value::String(lines.join("\n"))
}

fn compact_set_props_response(val: Value) -> Value {
	let ok = val.get("ok").and_then(Value::as_bool).unwrap_or(false);
	if let Some(results) = val.get("results").and_then(Value::as_array) {
		let count = val.get("count").and_then(Value::as_u64).unwrap_or(results.len() as u64);
		let failed = val.get("failed").and_then(Value::as_u64).unwrap_or(0);
		let mut lines = vec![if ok {
			format!("OK ops={count}")
		} else {
			format!("ERR ops={count} failed={failed}")
		}];
		for item in results {
			let idx = item.get("index").and_then(Value::as_u64).unwrap_or(0);
			let op = item.get("op").and_then(Value::as_str).unwrap_or("set");
			let item_ok = item.get("ok").and_then(Value::as_bool).unwrap_or(false);
			if !item_ok {
				let mut detail = item
					.get("error")
					.and_then(Value::as_str)
					.map(str::to_owned)
					.or_else(|| {
						item.get("errors")
							.and_then(Value::as_array)
							.map(|arr| arr.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("; "))
					})
					.unwrap_or_else(|| "failed".into());
				if let Some(last) = item.get("lastValidPath").and_then(Value::as_str) {
					if let Some(closest) = item.get("closestChildren").and_then(Value::as_array) {
						let names: Vec<&str> = closest.iter().filter_map(Value::as_str).collect();
						detail.push_str(&format!(" (lastValid={last}; closest: {})", names.join(", ")));
					}
				}
				lines.push(format!("  #{idx} {op} FAIL: {detail}"));
			} else if op == "create" || op == "clone" {
				let path = item.get("path").and_then(Value::as_str).unwrap_or("?");
				let extra = item
					.get("createdCount")
					.and_then(Value::as_u64)
					.map(|n| format!(" ({n} insts)"))
					.unwrap_or_default();
				lines.push(format!("  + {path}{extra}"));
			}
		}
		return Value::String(lines.join("\n"));
	}

	if !ok {
		let mut lines = vec![format_error_with_hints(&val)];
		if let Some(errs) = val.get("errors").and_then(Value::as_array) {
			for e in errs {
				if let Some(s) = e.as_str() {
					lines.push(format!("  - {s}"));
				}
			}
		}
		return Value::String(lines.join("\n"));
	}
	let path = val.get("path").and_then(Value::as_str).unwrap_or("?");
	let mut parts = vec![format!("OK {path}")];
	for (key, label) in [
		("updatedProperties", "props"),
		("updatedAttributes", "attrs"),
		("tagsAdded", "+tags"),
		("tagsRemoved", "-tags"),
	] {
		if let Some(arr) = val.get(key).and_then(Value::as_array) {
			let items: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
			if !items.is_empty() {
				parts.push(format!("{label}:{}", items.join(",")));
			}
		}
	}
	Value::String(parts.join(" | "))
}

fn compact_check_text(report: &check::CheckReport) -> Value {
	let warn_count = report.warnings.len();
	let mut lines = vec![if report.ok {
		if warn_count == 0 {
			"OK 0 issues".into()
		} else {
			format!("OK 0 issues, {warn_count} warnings")
		}
	} else {
		format!("ERR {} issues, {warn_count} warnings", report.issue_count)
	}];
	for issue in &report.issues {
		lines.push(format!(
			"E {}:{}:{} {}",
			issue.file.as_deref().unwrap_or("<script>"),
			issue.line,
			issue.column,
			issue.message
		));
	}
	for w in report.warnings.iter().take(30) {
		lines.push(format!(
			"W {}:{} [{}] {}",
			w.file.as_deref().unwrap_or("<script>"),
			w.line,
			w.rule,
			w.message
		));
	}
	if warn_count > 30 {
		lines.push(format!("... +{} more warnings", warn_count - 30));
	}
	for t in report.traps.iter().take(30) {
		lines.push(format!(
			"T {}:{} [{}] {}",
			t.file.as_deref().unwrap_or("<script>"),
			t.line,
			t.rule,
			t.message
		));
	}
	if report.trap_count > 30 {
		lines.push(format!("... +{} more traps", report.trap_count - 30));
	}
	if let Some(ref tc) = report.typecheck {
		if !tc.available {
			lines.push(format!(
				"typecheck: unavailable ({})",
				tc.message.as_deref().unwrap_or("luau-analyze not installed")
			));
		} else {
			lines.push(format!(
				"typecheck: {} errors, {} warnings ({})",
				tc.error_count,
				tc.warning_count,
				tc.binary.as_deref().unwrap_or("luau-analyze")
			));
			for d in tc.diagnostics.iter().take(30) {
				let tag = if d.severity == "error" { "TE" } else { "TW" };
				lines.push(format!(
					"{tag} {}:{}:{} [{}] {}",
					d.file, d.line, d.column, d.code, d.message
				));
			}
			if tc.diagnostics.len() > 30 {
				lines.push(format!("... +{} more typecheck diagnostics", tc.diagnostics.len() - 30));
			}
		}
	}
	Value::String(lines.join("\n"))
}

fn compact_project_map_text(val: Value) -> Value {
	if let Some(entries) = val.get("entries").and_then(Value::as_array) {
		let total = val.get("total").and_then(Value::as_u64).unwrap_or(entries.len() as u64);
		let trunc = if val.get("truncated").and_then(Value::as_bool).unwrap_or(false) {
			" truncated"
		} else {
			""
		};
		let mut lines = vec![format!("# project-map ({total}{trunc})")];
		for entry in entries {
			if let Some(s) = entry.as_str() {
				lines.push(s.to_owned());
			}
		}
		if lines.len() > 1 || total == 0 {
			return Value::String(lines.join("\n"));
		}
	}
	val
}

fn compact_exec_response(val: Value) -> Value {
	let ok = val.get("ok").and_then(Value::as_bool).unwrap_or(false);
	let mode = val.get("mode").and_then(Value::as_str).unwrap_or("edit");
	let dur = val.get("durationMs").and_then(Value::as_u64).unwrap_or(0);
	let mut lines = Vec::new();
	if ok {
		let mut head = format!("OK exec({mode}) {dur}ms");
		if let Some(res) = val.get("result") {
			if !res.is_null() {
				let res_str = match res {
					Value::String(s) => s.clone(),
					other => serde_json::to_string(other).unwrap_or_default(),
				};
				head.push_str(&format!(" | result={res_str}"));
			}
		}
		lines.push(head);
	} else {
		let code = val
			.get("errorCode")
			.and_then(Value::as_str)
			.map(|c| format!(" [{c}]"))
			.unwrap_or_default();
		let err = val.get("error").and_then(Value::as_str).unwrap_or("exec failed");
		lines.push(format!("ERR{code} exec({mode}) {dur}ms: {err}"));
		if let Some(tb) = val.get("traceback").and_then(Value::as_str) {
			let short: Vec<&str> = tb.lines().take(5).collect();
			if !short.is_empty() {
				lines.push(format!("  trace: {}", short.join(" | ")));
			}
		}
		if let Some(frames) = val.get("mappedStack").and_then(Value::as_array) {
			for frame in frames.iter().take(4) {
				let dp = frame.get("diskPath").and_then(Value::as_str).unwrap_or("?");
				let ln = frame
					.get("line")
					.and_then(Value::as_u64)
					.map(|n| format!(":{n}"))
					.unwrap_or_default();
				lines.push(format!("  at {dp}{ln}"));
				if let Some(ctx) = frame.get("context").and_then(Value::as_array) {
					for c in ctx {
						if let Some(s) = c.as_str() {
							lines.push(format!("    {s}"));
						}
					}
				}
			}
		}
	}
	if let Some(logs) = val.get("logs").and_then(Value::as_array) {
		for l in logs {
			let lvl = l.get("level").and_then(Value::as_str).unwrap_or("print");
			let msg = l.get("message").and_then(Value::as_str).unwrap_or("");
			lines.push(format!("  [{lvl}] {msg}"));
		}
	}
	if let Some(drop_n) = val.get("logsTruncated").and_then(Value::as_u64).filter(|&n| n > 0) {
		lines.push(format!("  ... +{drop_n} logs truncated"));
	}
	Value::String(lines.join("\n"))
}

fn compact_list_response(sessions: &[Value]) -> Value {
	if sessions.is_empty() {
		return Value::String("sessions: 0 running".into());
	}
	let mut lines = vec![format!("# sessions ({})", sessions.len())];
	for s in sessions {
		let id = s.get("id").and_then(Value::as_str).unwrap_or("?");
		let addr = s.get("address").and_then(Value::as_str).unwrap_or("-");
		let proj = s
			.get("activeProject")
			.and_then(Value::as_str)
			.or_else(|| {
				if s.get("multiProject").and_then(Value::as_bool).unwrap_or(false) {
					None
				} else {
					s.get("projectName")
						.and_then(Value::as_str)
						.or_else(|| s.get("project").and_then(Value::as_str))
				}
			})
			.map(str::to_owned)
			.unwrap_or_else(|| {
				if s.get("multiProject").and_then(Value::as_bool).unwrap_or(false) {
					let n = s.get("routeCount").and_then(Value::as_u64).unwrap_or(0);
					format!("workspace({n})")
				} else {
					String::from("-")
				}
			});
		let conn = if s.get("studioConnected").and_then(Value::as_bool).unwrap_or(false) {
			let mode = s.get("studioMode").and_then(Value::as_str).unwrap_or("edit");
			format!("connected({mode})")
		} else if s.get("healthy").and_then(Value::as_bool).unwrap_or(false) {
			"waiting".into()
		} else {
			"unhealthy".into()
		};
		let place = s
			.get("placeId")
			.and_then(Value::as_u64)
			.map(|p| format!(" place={p}"))
			.unwrap_or_default();
		let ws_extra = s
			.get("workspaceClients")
			.and_then(Value::as_array)
			.filter(|arr| arr.len() > 1)
			.map(|arr| {
				let names: Vec<String> = arr
					.iter()
					.map(|wc| {
						let p = wc.get("project").and_then(Value::as_str).unwrap_or("?");
						let m = wc.get("studioMode").and_then(Value::as_str).unwrap_or("edit");
						format!("{p}({m})")
					})
					.collect();
				format!(" | studios=[{}]", names.join(", "))
			})
			.unwrap_or_default();
		lines.push(format!("{id} | {addr} | {proj} | {conn}{place}{ws_extra}"));
	}
	Value::String(lines.join("\n"))
}

fn compact_audit_assets_response(val: Value) -> Value {
	let ok = val.get("ok").and_then(Value::as_bool).unwrap_or(false);
	let refs = val.get("totalReferences").and_then(Value::as_u64).unwrap_or(0);
	let uniq = val.get("uniqueAssetCount").and_then(Value::as_u64).unwrap_or(0);
	let errs = val.get("errorCount").and_then(Value::as_u64).unwrap_or(0);
	let warns = val.get("warningCount").and_then(Value::as_u64).unwrap_or(0);
	let mut lines = vec![format!(
		"{} assets refs={refs} unique={uniq} errors={errs} warns={warns}",
		if ok { "OK" } else { "ERR" }
	)];
	if let Some(issues) = val.get("issues").and_then(Value::as_array) {
		for issue in issues.iter().take(25) {
			let sev = issue.get("severity").and_then(Value::as_str).unwrap_or("warn");
			let msg = issue.get("message").and_then(Value::as_str).unwrap_or("");
			let loc = issue
				.get("file")
				.or_else(|| issue.get("instancePath"))
				.or_else(|| issue.get("path"))
				.and_then(Value::as_str)
				.unwrap_or("?");
			lines.push(format!("  [{sev}] {loc}: {msg}"));
		}
	}
	if let Some(checks) = val.get("studioChecks").and_then(Value::as_array) {
		for c in checks.iter().take(15) {
			let id = c
				.get("assetId")
				.and_then(|v| {
					v.as_u64()
						.map(|n| n.to_string())
						.or_else(|| v.as_str().map(str::to_owned))
				})
				.unwrap_or_else(|| String::from("?"));
			let msg = c.get("error").and_then(Value::as_str).unwrap_or("failed");
			let extra = c
				.get("timeLength")
				.and_then(Value::as_f64)
				.map(|tl| format!(" (timeLength={tl}s)"))
				.unwrap_or_default();
			lines.push(format!("  [studio] {id}{extra}: {msg}"));
		}
	}
	if let Some(resolved) = val.get("resolvedImages").and_then(Value::as_array) {
		if !resolved.is_empty() {
			lines.push(format!("# resolvedImages ({})", resolved.len()));
			for r in resolved.iter().take(25) {
				let decal = r.get("decalUrl").and_then(Value::as_str).unwrap_or("?");
				let img = r.get("imageUrl").and_then(Value::as_str).unwrap_or("?");
				lines.push(format!("  {decal} -> {img}"));
			}
		}
	}
	Value::String(lines.join("\n"))
}

fn compact_resolve_assets_response(val: Value) -> Value {
	if val.get("error").is_some() || val.get("errorCode").is_some() || val.get("ok") == Some(&Value::Bool(false)) {
		return Value::String(format_error_with_hints(&val));
	}
	let scanned = val.get("scannedInstances").and_then(Value::as_u64).unwrap_or(0);
	let refs = val.get("scannedReferences").and_then(Value::as_u64).unwrap_or(0);
	let uniq = val.get("uniqueAssetCount").and_then(Value::as_u64).unwrap_or(0);
	let decals = val.get("decalCount").and_then(Value::as_u64).unwrap_or(0);
	let mismatches = val.get("mismatchCount").and_then(Value::as_u64).unwrap_or(0);
	let fixed = val.get("fixedCount").and_then(Value::as_u64).unwrap_or(0);
	let clean = val
		.get("clean")
		.and_then(Value::as_bool)
		.unwrap_or((decals.saturating_sub(fixed) + mismatches) == 0);

	let mut lines = vec![format!(
		"OK resolve-assets{} scanned={scanned} refs={refs} unique={uniq} decals={decals} mismatches={mismatches} fixed={fixed}",
		if clean { " clean" } else { " mismatches_found" }
	)];

	if let Some(issues) = val.get("issues").and_then(Value::as_array) {
		for issue in issues.iter().take(40) {
			let kind = issue.get("kind").and_then(Value::as_str).unwrap_or("?");
			let path = issue.get("path").and_then(Value::as_str).unwrap_or("?");
			let prop = issue.get("property").and_then(Value::as_str).unwrap_or("?");
			let cur = issue.get("assetUrl").and_then(Value::as_str).unwrap_or("?");
			let fixed_tag = if issue.get("fixed").and_then(Value::as_bool) == Some(true) {
				" [FIXED]"
			} else {
				""
			};
			if let Some(res_url) = issue.get("resolvedImageUrl").and_then(Value::as_str) {
				lines.push(format!("  [{kind}] {path}.{prop}: {cur} -> {res_url}{fixed_tag}"));
			} else {
				let msg = issue.get("message").and_then(Value::as_str).unwrap_or("");
				lines.push(format!("  [{kind}] {path}.{prop}: {msg}"));
			}
		}
	}

	if let Some(resolved_ids) = val.get("resolvedIds").and_then(Value::as_array) {
		for item in resolved_ids.iter().take(40) {
			let cur = item.get("assetUrl").and_then(Value::as_str).unwrap_or("?");
			let tname = item.get("assetTypeName").and_then(Value::as_str).unwrap_or("?");
			if let Some(img) = item.get("resolvedImageUrl").and_then(Value::as_str) {
				lines.push(format!("  [id] {cur} ({tname}) -> {img}"));
			} else if let Some(err) = item.get("error").and_then(Value::as_str) {
				lines.push(format!("  [id] {cur}: ERR {err}"));
			} else {
				lines.push(format!("  [id] {cur} ({tname}) ok"));
			}
		}
	}

	Value::String(lines.join("\n"))
}

fn compact_pull_response(val: Value) -> Value {
	if !val.get("ok").and_then(Value::as_bool).unwrap_or(false) {
		return Value::String(format_error_with_hints(&val));
	}
	let a = val.get("additions").and_then(Value::as_u64).unwrap_or(0);
	let u = val.get("updates").and_then(Value::as_u64).unwrap_or(0);
	let r = val.get("removals").and_then(Value::as_u64).unwrap_or(0);
	let fw = val.get("filesWritten").and_then(Value::as_u64).unwrap_or(0);
	let dry = if val.get("dryRun").and_then(Value::as_bool).unwrap_or(false) {
		" dryRun"
	} else {
		""
	};
	let sample = val
		.get("writtenPaths")
		.and_then(Value::as_array)
		.map(|arr| {
			arr.iter()
				.take(5)
				.filter_map(Value::as_str)
				.collect::<Vec<_>>()
				.join(", ")
		})
		.filter(|s| !s.is_empty());
	match sample {
		Some(s) => Value::String(format!("OK pull +{a} ~{u} -{r} filesWritten={fw}{dry} [{s}]")),
		None => Value::String(format!("OK pull +{a} ~{u} -{r} filesWritten={fw}{dry}")),
	}
}

fn compact_save_response(val: Value) -> Value {
	if !val.get("ok").and_then(Value::as_bool).unwrap_or(false) {
		return Value::String(format_error_with_hints(&val));
	}
	let drafts = val.get("committedDrafts").and_then(Value::as_u64).unwrap_or(0);
	let method = val.get("method").and_then(Value::as_str).unwrap_or("studio");
	Value::String(format!("OK save method={method} committedDrafts={drafts}"))
}

fn compact_diagnose_response(val: Value) -> Value {
	if !val.get("ok").and_then(Value::as_bool).unwrap_or(false) {
		return Value::String(format_error_with_hints(&val));
	}
	let scope = val.get("scope").and_then(Value::as_str).unwrap_or("all");
	let place = val.get("placeName").and_then(Value::as_str).unwrap_or("?");
	let pid = val.get("placeId").and_then(Value::as_u64).unwrap_or(0);
	let mode = val
		.get("studioMode")
		.and_then(Value::as_str)
		.or_else(|| {
			val.get("daemon")
				.and_then(|d| d.get("studioMode"))
				.and_then(Value::as_str)
		})
		.unwrap_or("edit");
	let mut head = vec![format!("# diagnose({scope}) {place} place={pid} mode={mode}")];
	if let Some(mb) = val.get("memoryMb").and_then(Value::as_f64) {
		head.push(format!("mem={mb:.1}MB"));
	}
	if let Some(cnt) = val.get("instanceCount").and_then(Value::as_u64) {
		head.push(format!("inst={cnt}"));
	}
	if val
		.get("daemon")
		.and_then(|d| d.get("liveOnly"))
		.and_then(Value::as_bool)
		== Some(true)
	{
		head.push("liveOnly".into());
	}
	let mut lines = vec![head.join(" | ")];

	if let Some(h) = val.get("health") {
		let sc = h.get("scripts");
		let sv = sc.and_then(|s| s.get("server")).and_then(Value::as_u64).unwrap_or(0);
		let cl = sc.and_then(|s| s.get("client")).and_then(Value::as_u64).unwrap_or(0);
		let md = sc.and_then(|s| s.get("module")).and_then(Value::as_u64).unwrap_or(0);
		let dis = sc.and_then(|s| s.get("disabled")).and_then(Value::as_u64).unwrap_or(0);
		let parts = h.get("parts").and_then(Value::as_u64).unwrap_or(0);
		let guis = h.get("screenGuis").and_then(Value::as_u64).unwrap_or(0);
		let rems = h.get("remotes").and_then(Value::as_u64).unwrap_or(0);
		let tech = h.get("lightingTech").and_then(Value::as_str).unwrap_or("?");
		let stream = h.get("streamingEnabled").and_then(Value::as_bool).unwrap_or(false);
		lines.push(format!(
			"health: scripts={sv}S/{cl}C/{md}M(dis={dis}) parts={parts} guis={guis} remotes={rems} light={tech} stream={stream}"
		));
		if let Some(logs) = h.get("logs") {
			let errs = logs.get("errors").and_then(Value::as_u64).unwrap_or(0);
			let warns = logs.get("warns").and_then(Value::as_u64).unwrap_or(0);
			lines.push(format!("studioLogs: errors={errs} warns={warns}"));
			if let Some(rec) = logs.get("recent").and_then(Value::as_array) {
				for e in rec.iter().take(6) {
					let lvl = e.get("level").and_then(Value::as_str).unwrap_or("warn");
					let msg = e.get("msg").and_then(Value::as_str).unwrap_or("");
					let cnt = e.get("count").and_then(Value::as_u64).unwrap_or(1);
					let file = e
						.get("file")
						.and_then(Value::as_str)
						.map(|f| format!(" -> {f}"))
						.unwrap_or_default();
					let mult = if cnt > 1 { format!(" x{cnt}") } else { String::new() };
					lines.push(crate::core::truncate_log_line(
						&format!("  [{lvl}{mult}] {msg}{file}"),
						350,
					));
					if let Some(st) = e.get("stack").and_then(Value::as_str) {
						lines.push(crate::core::truncate_log_line(&format!("    stack: {st}"), 350));
					}
				}
			}
		}
	}

	if let Some(drifted) = val.get("driftedScripts").and_then(Value::as_array) {
		for d in drifted.iter().take(10) {
			lines.push(format!(
				"  DRIFT {} [{}] ({})",
				d.get("file").and_then(Value::as_str).unwrap_or("?"),
				d.get("instancePath").and_then(Value::as_str).unwrap_or("?"),
				d.get("reason").and_then(Value::as_str).unwrap_or("remote drift")
			));
		}
	}
	if let Some(chk) = val.get("check") {
		let syn = chk.get("syntaxCount").and_then(Value::as_u64).unwrap_or(0);
		let lint = chk.get("lintCount").and_then(Value::as_u64).unwrap_or(0);
		lines.push(format!("check: syntax={syn} lint={lint}"));
		if let Some(issues) = chk.get("issues").and_then(Value::as_array) {
			for i in issues.iter().take(5) {
				lines.push(format!(
					"  E {}:{} {}",
					i.get("file").and_then(Value::as_str).unwrap_or("?"),
					i.get("line").and_then(Value::as_u64).unwrap_or(0),
					i.get("message").and_then(Value::as_str).unwrap_or("")
				));
			}
		}
		if let Some(warns) = chk.get("warnings").and_then(Value::as_array) {
			for w in warns.iter().take(5) {
				lines.push(format!(
					"  W {}:{} [{}] {}",
					w.get("file").and_then(Value::as_str).unwrap_or("?"),
					w.get("line").and_then(Value::as_u64).unwrap_or(0),
					w.get("rule").and_then(Value::as_str).unwrap_or("lint"),
					w.get("message").and_then(Value::as_str).unwrap_or("")
				));
			}
		}
	}

	if let Some(ui) = val.get("ui") {
		let st = ui.get("stats");
		let sg = st
			.and_then(|s| s.get("screenGuis"))
			.and_then(Value::as_u64)
			.unwrap_or(0);
		let go = st
			.and_then(|s| s.get("guiObjects"))
			.and_then(Value::as_u64)
			.unwrap_or(0);
		let off = st
			.and_then(|s| s.get("offsetCount"))
			.and_then(Value::as_u64)
			.unwrap_or(0);
		let clip = st
			.and_then(|s| s.get("textClippedCount"))
			.and_then(Value::as_u64)
			.unwrap_or(0);
		let emp = st
			.and_then(|s| s.get("emptyImageCount"))
			.and_then(Value::as_u64)
			.unwrap_or(0);
		let zero = st
			.and_then(|s| s.get("zeroSizeCount"))
			.and_then(Value::as_u64)
			.unwrap_or(0);
		lines.push(format!(
			"ui: screenGuis={sg} objs={go} offset={off} clipped={clip} emptyImg={emp} zeroSize={zero}"
		));
		if let Some(issues) = ui.get("issues").and_then(Value::as_array) {
			for it in issues.iter().take(10) {
				lines.push(format!(
					"  [{}] {} | {}",
					it.get("kind").and_then(Value::as_str).unwrap_or("ui"),
					it.get("path").and_then(Value::as_str).unwrap_or("?"),
					it.get("detail").and_then(Value::as_str).unwrap_or("")
				));
			}
		}
	}

	if let Some(p) = val.get("perf") {
		lines.push(format!(
			"perf: parts={} unanchored={} shadows={} meshes={}(precise={}) particles={}(rate={}) shadowLights={} humanoids={} contacts={} moving={}",
			p.get("parts").and_then(Value::as_u64).unwrap_or(0),
			p.get("unanchored").and_then(Value::as_u64).unwrap_or(0),
			p.get("castShadowParts").and_then(Value::as_u64).unwrap_or(0),
			p.get("meshParts").and_then(Value::as_u64).unwrap_or(0),
			p.get("preciseCollisionMeshes").and_then(Value::as_u64).unwrap_or(0),
			p.get("activeParticles").and_then(Value::as_u64).unwrap_or(0),
			p.get("totalParticleRate").and_then(Value::as_f64).unwrap_or(0.0),
			p.get("shadowLights").and_then(Value::as_u64).unwrap_or(0),
			p.get("humanoids").and_then(Value::as_u64).unwrap_or(0),
			p.get("contacts").and_then(Value::as_u64).unwrap_or(0),
			p.get("movingPrimitives").and_then(Value::as_u64).unwrap_or(0),
		));
		if let Some(samples) = p.get("preciseSamples").and_then(Value::as_array) {
			let list: Vec<&str> = samples.iter().filter_map(Value::as_str).take(5).collect();
			if !list.is_empty() {
				lines.push(format!("  preciseMeshes: {}", list.join(", ")));
			}
		}
	}

	if let Some(r) = val.get("remotes") {
		let total = r.get("total").and_then(Value::as_u64).unwrap_or(0);
		let orph = r.get("orphanCount").and_then(Value::as_u64).unwrap_or(0);
		lines.push(format!("remotes: total={total} orphans={orph}"));
		if orph > 0 {
			if let Some(orphans) = r.get("orphans").and_then(Value::as_array) {
				for o in orphans.iter().take(10) {
					lines.push(format!(
						"  [{}] {} [{}]",
						o.get("reason").and_then(Value::as_str).unwrap_or("orphan"),
						o.get("path").and_then(Value::as_str).unwrap_or("?"),
						o.get("class").and_then(Value::as_str).unwrap_or("Remote")
					));
				}
			}
		} else if scope == "remotes" {
			if let Some(items) = r.get("items").and_then(Value::as_array) {
				for it in items.iter().take(20) {
					lines.push(format!(
						"  {} [{}] S={} C={}",
						it.get("path").and_then(Value::as_str).unwrap_or("?"),
						it.get("class").and_then(Value::as_str).unwrap_or("?"),
						it.get("serverRefs").and_then(Value::as_u64).unwrap_or(0),
						it.get("clientRefs").and_then(Value::as_u64).unwrap_or(0),
					));
				}
			}
		}
	}

	if let Some(ph) = val.get("physics") {
		let groups: Vec<&str> = ph
			.get("collisionGroups")
			.and_then(Value::as_array)
			.map(|a| a.iter().filter_map(Value::as_str).collect())
			.unwrap_or_default();
		lines.push(format!(
			"physics: gravity={} stream={} unanchored={} constraints={} groups=[{}]",
			ph.get("gravity").and_then(Value::as_f64).unwrap_or(196.2),
			ph.get("streamingEnabled").and_then(Value::as_bool).unwrap_or(false),
			ph.get("unanchoredParts").and_then(Value::as_u64).unwrap_or(0),
			ph.get("constraints").and_then(Value::as_u64).unwrap_or(0),
			groups.join(",")
		));
	}

	if let Some(pt) = val.get("lastPlaytest") {
		let matched = pt.get("totalMatched").and_then(Value::as_u64).unwrap_or(0);
		lines.push(format!("lastPlaytest: {matched} warn/err"));
		if let Some(logs) = pt.get("logs").and_then(Value::as_array) {
			for e in logs.iter().take(8) {
				let role = e.get("role").and_then(Value::as_str).unwrap_or("?");
				let lvl = e.get("level").and_then(Value::as_str).unwrap_or("warn");
				let msg = e.get("msg").and_then(Value::as_str).unwrap_or("");
				let file = e
					.get("file")
					.and_then(Value::as_str)
					.map(|f| format!(" -> {f}"))
					.unwrap_or_default();
				lines.push(crate::core::truncate_log_line(
					&format!("  [{role}:{lvl}] {msg}{file}"),
					350,
				));
				if let Some(st) = e.get("stack").and_then(Value::as_str) {
					lines.push(crate::core::truncate_log_line(&format!("    stack: {st}"), 350));
				}
			}
		}
	}

	Value::String(lines.join("\n"))
}

fn compact_batch_response(val: Value) -> Value {
	if !val.get("ok").and_then(Value::as_bool).unwrap_or(false) && val.get("results").is_none() {
		return Value::String(format_error_with_hints(&val));
	}
	let count = val.get("count").and_then(Value::as_u64).unwrap_or(0);
	let failed = val.get("failed").and_then(Value::as_u64).unwrap_or(0);
	let mut sections = vec![if failed == 0 {
		format!("# batch ({count} ok)")
	} else {
		format!("# batch ({count} total, {failed} failed)")
	}];
	if let Some(results) = val.get("results").and_then(Value::as_array) {
		let per_section_cap = (5800usize / results.len().max(1)).max(800);
		for (idx, item) in results.iter().enumerate() {
			let kind = item.get("kind").and_then(Value::as_str).unwrap_or("query");
			let data = item.get("data").cloned().unwrap_or(Value::Null);
			let rendered = match kind {
				"tree" => compact_tree_response(data),
				"inspect" => compact_inspect_response(data),
				"logs" => compact_logs_response(data),
				"search" => compact_search_response(data),
				"diagnose" => compact_diagnose_response(data),
				_ => data,
			};
			let raw_text = match rendered {
				Value::String(s) => s,
				other => serde_json::to_string(&other).unwrap_or_default(),
			};
			let text = enforce_mcp_char_budget(raw_text, per_section_cap, kind);
			sections.push(format!("## [{idx}] {kind}\n{text}"));
		}
	}
	Value::String(sections.join("\n"))
}

fn compact_smoke_play_response(val: &Value) -> Value {
	let ok = val.get("ok").and_then(Value::as_bool).unwrap_or(false);
	let dur = val.get("durationSec").and_then(Value::as_f64).unwrap_or(0.0);
	let boot = val.get("bootTimeMs").and_then(Value::as_u64).unwrap_or(0);
	let srv = val.get("serverConnected").and_then(Value::as_bool).unwrap_or(false);
	let cli = val.get("clientConnected").and_then(Value::as_bool).unwrap_or(false);
	let spawn = val.get("playerSpawned").and_then(Value::as_bool).unwrap_or(false);
	let void_fall = val.get("fellToVoid").and_then(Value::as_bool).unwrap_or(false);
	let srv_errs = val.get("serverErrors").and_then(Value::as_array);
	let cli_errs = val.get("clientErrors").and_then(Value::as_array);
	let asset_errs = val.get("assetErrors").and_then(Value::as_array);
	let warns = val.get("warnings").and_then(Value::as_array);

	let mut head = vec![
		if ok { "OK smoke" } else { "ERR smoke" }.to_string(),
		format!("{dur:.1}s(boot={boot}ms)"),
		format!("srv={srv} cli={cli} spawn={spawn}"),
	];
	if void_fall {
		head.push("VOID_FALL".into());
	}
	if let Some(pos) = val.get("playerPos").and_then(format_vec3_compact) {
		head.push(format!("pos=({pos})"));
	}
	if let Some(hp) = val.get("humanoidHealth").and_then(Value::as_f64) {
		head.push(format!("hp={hp:.0}"));
	}
	let e_srv = srv_errs.map_or(0, Vec::len);
	let e_cli = cli_errs.map_or(0, Vec::len);
	let e_ast = asset_errs.map_or(0, Vec::len);
	let w_cnt = warns.map_or(0, Vec::len);
	head.push(format!("err={e_srv}S/{e_cli}C/{e_ast}A warn={w_cnt}"));

	let mut lines = vec![head.join(" | ")];
	if let Some(reasons) = val.get("failureReasons").and_then(Value::as_array) {
		for r in reasons.iter().take(8) {
			if let Some(s) = r.as_str() {
				lines.push(format!("FAIL: {s}"));
			}
		}
	}
	if let Some(err) = val.get("error").and_then(Value::as_str) {
		lines.push(format!("error: {err}"));
	}
	for (label, list) in [("srvErr", srv_errs), ("cliErr", cli_errs), ("assetErr", asset_errs)] {
		if let Some(arr) = list {
			for e in arr.iter().take(8) {
				let msg = e
					.get("msg")
					.or_else(|| e.get("message"))
					.and_then(Value::as_str)
					.unwrap_or("");
				let cnt = e.get("count").and_then(Value::as_u64).unwrap_or(1);
				let file = e
					.get("file")
					.and_then(Value::as_str)
					.map(|f| format!(" -> {f}"))
					.unwrap_or_default();
				let mult = if cnt > 1 { format!(" x{cnt}") } else { String::new() };
				lines.push(crate::core::truncate_log_line(
					&format!("  [{label}{mult}] {msg}{file}"),
					350,
				));
			}
			if arr.len() > 8 {
				lines.push(format!("  ... +{} more {label}", arr.len() - 8));
			}
		}
	}
	if let Some(arr) = warns {
		for w in arr.iter().take(5) {
			let msg = w
				.get("msg")
				.or_else(|| w.get("message"))
				.and_then(Value::as_str)
				.unwrap_or("");
			let cnt = w.get("count").and_then(Value::as_u64).unwrap_or(1);
			let mult = if cnt > 1 { format!(" x{cnt}") } else { String::new() };
			lines.push(crate::core::truncate_log_line(&format!("  [warn{mult}] {msg}"), 300));
		}
		if arr.len() > 5 {
			lines.push(format!("  ... +{} more warns", arr.len() - 5));
		}
	}
	if let Some(ui) = val.get("uiCheck") {
		let ui_ok = ui.get("ok").and_then(Value::as_bool).unwrap_or(true);
		let issues = ui.get("issues").and_then(Value::as_array);
		let icnt = issues.map_or(0, Vec::len);
		lines.push(format!("uiCheck: ok={ui_ok} issues={icnt}"));
		if let Some(arr) = issues {
			for it in arr.iter().take(10) {
				let kind = it.get("kind").and_then(Value::as_str).unwrap_or("ui");
				let path = it.get("path").and_then(Value::as_str).unwrap_or("?");
				let detail = it.get("detail").and_then(Value::as_str).unwrap_or("");
				lines.push(format!("  [{kind}] {path} | {detail}"));
			}
			if arr.len() > 10 {
				lines.push(format!("  ... +{} more ui issues", arr.len() - 10));
			}
		}
	}
	for (label, key) in [
		("trigger", "triggerResult"),
		("clientProbe", "clientProbe"),
		("serverProbe", "serverProbe"),
	] {
		if let Some(p) = val.get(key) {
			let p_ok = p.get("ok").and_then(Value::as_bool).unwrap_or(false);
			let p_res = p
				.get("result")
				.map(|r| serde_json::to_string(r).unwrap_or_default())
				.or_else(|| p.get("error").and_then(Value::as_str).map(str::to_owned))
				.unwrap_or_default();
			lines.push(crate::core::truncate_log_line(
				&format!("{label}: ok={p_ok} {p_res}"),
				350,
			));
		}
	}
	Value::String(lines.join("\n"))
}

fn compact_ship_response(val: Value) -> Value {
	let ok = val.get("ok").and_then(Value::as_bool).unwrap_or(false);
	let verdict = val
		.get("verdict")
		.and_then(Value::as_str)
		.unwrap_or(if ok { "PASS" } else { "FAIL" });
	let stage = val.get("stage").and_then(Value::as_str).unwrap_or("done");
	let ms = val.get("totalDurationMs").and_then(Value::as_u64).unwrap_or(0);
	let mut head = vec![format!("{verdict} ship stage={stage} ({ms}ms)")];

	if let Some(chk) = val.get("check") {
		let ic = chk.get("issueCount").and_then(Value::as_u64).unwrap_or(0);
		let tc_traps = chk.get("trapCount").and_then(Value::as_u64).unwrap_or(0);
		let mut s = format!("check:err={ic},traps={tc_traps}");
		if let Some(tc) = chk.get("typecheck") {
			let te = tc.get("errorCount").and_then(Value::as_u64).unwrap_or(0);
			let tw = tc.get("warningCount").and_then(Value::as_u64).unwrap_or(0);
			s.push_str(&format!(",tc={te}E/{tw}W"));
		}
		head.push(s);
	}
	if let Some(p) = val.get("push") {
		let a = p.get("additions").and_then(Value::as_u64).unwrap_or(0);
		let u = p.get("updates").and_then(Value::as_u64).unwrap_or(0);
		let r = p.get("removals").and_then(Value::as_u64).unwrap_or(0);
		head.push(format!("push:+{a}~{u}-{r}"));
	}
	if let Some(sm) = val.get("smoke") {
		if sm.get("skipped").and_then(Value::as_bool) == Some(true) {
			head.push("smoke:skipped".into());
		} else {
			let sm_ok = sm.get("ok").and_then(Value::as_bool).unwrap_or(false);
			let spawn = sm.get("playerSpawned").and_then(Value::as_bool).unwrap_or(false);
			head.push(format!("smoke:ok={sm_ok},spawn={spawn}"));
		}
	}

	let mut lines = vec![head.join(" | ")];
	if let Some(reasons) = val.get("failureReasons").and_then(Value::as_array) {
		for r in reasons.iter().take(8) {
			if let Some(s) = r.as_str() {
				lines.push(format!("FAIL: {s}"));
			}
		}
	}
	if let Some(drifted) = val.get("driftedScripts").and_then(Value::as_array) {
		for d in drifted.iter().take(10) {
			lines.push(format!(
				"  DRIFT {} [{}] ({})",
				d.get("file").and_then(Value::as_str).unwrap_or("?"),
				d.get("instancePath").and_then(Value::as_str).unwrap_or("?"),
				d.get("reason").and_then(Value::as_str).unwrap_or("remote drift")
			));
		}
	}
	if let Some(chk) = val.get("check") {
		if let Some(issues) = chk.get("issues").and_then(Value::as_array) {
			for i in issues.iter().take(10) {
				lines.push(format!(
					"  E {}:{} {}",
					i.get("file").and_then(Value::as_str).unwrap_or("?"),
					i.get("line").and_then(Value::as_u64).unwrap_or(0),
					i.get("message").and_then(Value::as_str).unwrap_or("")
				));
			}
			if issues.len() > 10 {
				lines.push(format!("  ... +{} more check issues", issues.len() - 10));
			}
		}
		if let Some(traps) = chk.get("traps").and_then(Value::as_array) {
			let limit = if ok { 5 } else { 10 };
			for t in traps.iter().take(limit) {
				lines.push(format!(
					"  T {}:{} [{}] {}",
					t.get("file").and_then(Value::as_str).unwrap_or("?"),
					t.get("line").and_then(Value::as_u64).unwrap_or(0),
					t.get("rule").and_then(Value::as_str).unwrap_or("trap"),
					t.get("message").and_then(Value::as_str).unwrap_or("")
				));
			}
			if traps.len() > limit {
				lines.push(format!("  ... +{} more traps", traps.len() - limit));
			}
		}
		if let Some(diags) = chk
			.get("typecheck")
			.and_then(|tc| tc.get("diagnostics"))
			.and_then(Value::as_array)
		{
			for d in diags.iter().take(10) {
				let tag = if d.get("severity").and_then(Value::as_str) == Some("error") {
					"TE"
				} else {
					"TW"
				};
				lines.push(format!(
					"  {tag} {}:{} [{}] {}",
					d.get("file").and_then(Value::as_str).unwrap_or("?"),
					d.get("line").and_then(Value::as_u64).unwrap_or(0),
					d.get("code").and_then(Value::as_str).unwrap_or("tc"),
					d.get("message").and_then(Value::as_str).unwrap_or("")
				));
			}
			if diags.len() > 10 {
				lines.push(format!("  ... +{} more typecheck diagnostics", diags.len() - 10));
			}
		}
	}
	if let Some(p) = val.get("push") {
		if let Some(errs) = p.get("compileErrors").and_then(Value::as_array) {
			for e in errs.iter().take(8) {
				lines.push(format!(
					"  compile: {}:{} {}",
					e.get("file").and_then(Value::as_str).unwrap_or("?"),
					e.get("line").and_then(Value::as_u64).unwrap_or(0),
					e.get("msg").and_then(Value::as_str).unwrap_or("")
				));
			}
		}
		if let Some(mism) = p.get("mismatched").and_then(Value::as_array) {
			for m in mism.iter().take(8) {
				lines.push(format!(
					"  mismatch: {}",
					m.get("file").and_then(Value::as_str).unwrap_or("?")
				));
			}
		}
	}
	if let Some(a) = val.get("assets") {
		if a.get("clean").and_then(Value::as_bool) != Some(true) {
			if let Value::String(s) = compact_resolve_assets_response(a.clone()) {
				lines.push(s);
			}
		}
	}
	if let Some(sm) = val.get("smoke") {
		if sm.get("skipped").and_then(Value::as_bool) != Some(true) {
			if let Value::String(s) = compact_smoke_play_response(sm) {
				// Skip redundant first line if PASS and no smoke details beyond header
				let sm_lines: Vec<&str> = s.lines().collect();
				if !ok || sm_lines.len() > 1 {
					lines.push(s);
				}
			}
		}
	}
	Value::String(lines.join("\n"))
}

fn compact_install_mesh_response(val: Value) -> Value {
	if !val.get("ok").and_then(Value::as_bool).unwrap_or(false) {
		return Value::String(format_error_with_hints(&val));
	}
	let installed = val.get("installedCount").and_then(Value::as_u64).unwrap_or(0);
	let skipped = val.get("skippedCount").and_then(Value::as_u64).unwrap_or(0);
	let parent = val.get("parent").and_then(Value::as_str).unwrap_or("Workspace");
	let mesh = val.get("meshId").and_then(Value::as_str).unwrap_or("?");
	let snap = val.get("snapToGround").and_then(Value::as_bool).unwrap_or(false);
	let mut lines = vec![format!(
		"OK install-mesh installed={installed} skipped={skipped} snap={snap} parent={parent} mesh={mesh}"
	)];
	if let Some(arr) = val.get("instances").and_then(Value::as_array) {
		for inst in arr.iter().take(5) {
			let name = inst.get("name").and_then(Value::as_str).unwrap_or("?");
			let pos = inst
				.get("position")
				.and_then(format_vec3_compact)
				.map(|p| format!(" @({p})"))
				.unwrap_or_default();
			let size = inst
				.get("size")
				.and_then(format_vec3_compact)
				.map(|s| format!(" [{s}]"))
				.unwrap_or_default();
			let mat = inst
				.get("groundMaterial")
				.and_then(Value::as_str)
				.map(|m| format!(" on={m}"))
				.unwrap_or_default();
			lines.push(format!("  + {name}{pos}{size}{mat}"));
		}
		if arr.len() > 5 {
			lines.push(format!("  ... +{} more instances", arr.len() - 5));
		}
	}
	if let Some(arr) = val.get("skipped").and_then(Value::as_array) {
		for sk in arr.iter().take(5) {
			let reason = sk.get("reason").and_then(Value::as_str).unwrap_or("skipped");
			let idx = sk.get("index").and_then(Value::as_u64).unwrap_or(0);
			lines.push(format!("  skip #{idx}: {reason}"));
		}
		if skipped as usize > arr.len().min(5) {
			lines.push(format!("  ... +{} more skipped", skipped as usize - arr.len().min(5)));
		}
	}
	Value::String(lines.join("\n"))
}

fn compact_raycast_audit_response(val: Value) -> Value {
	if !val.get("ok").and_then(Value::as_bool).unwrap_or(false) {
		return Value::String(format_error_with_hints(&val));
	}
	let total = val.get("totalRays").and_then(Value::as_u64).unwrap_or(0);
	let hits = val.get("hitCount").and_then(Value::as_u64).unwrap_or(0);
	let misses = val.get("missCount").and_then(Value::as_u64).unwrap_or(0);
	let ratio = val.get("hitRatio").and_then(Value::as_f64).unwrap_or(0.0);
	let min_y = val
		.get("minHitY")
		.and_then(Value::as_f64)
		.map(|v| format!("{v:.1}"))
		.unwrap_or_else(|| "-".into());
	let max_y = val
		.get("maxHitY")
		.and_then(Value::as_f64)
		.map(|v| format!("{v:.1}"))
		.unwrap_or_else(|| "-".into());
	let avg_y = val
		.get("avgHitY")
		.and_then(Value::as_f64)
		.map(|v| format!("{v:.1}"))
		.unwrap_or_else(|| "-".into());
	let mut lines = vec![format!(
		"OK raycast rays={total} hit={hits} miss={misses} ({:.0}%) Y=[{min_y}..{max_y} avg={avg_y}]",
		ratio * 100.0
	)];
	if let Some(top) = val.get("topHits").and_then(Value::as_array) {
		for h in top.iter().take(8) {
			let p = h.get("path").and_then(Value::as_str).unwrap_or("?");
			let mat = h.get("material").and_then(Value::as_str).unwrap_or("?");
			let c = h.get("count").and_then(Value::as_u64).unwrap_or(0);
			lines.push(format!("  hit x{c} {p} [{mat}]"));
		}
		if top.len() > 8 {
			lines.push(format!("  ... +{} more surfaces", top.len() - 8));
		}
	}
	if let Some(holes) = val.get("holes").and_then(Value::as_array) {
		if !holes.is_empty() {
			let coords: Vec<String> = holes
				.iter()
				.take(8)
				.map(|h| {
					let x = h.get("x").and_then(Value::as_f64).unwrap_or(0.0);
					let z = h.get("z").and_then(Value::as_f64).unwrap_or(0.0);
					format!("({x:.0},{z:.0})")
				})
				.collect();
			let extra = if holes.len() > 8 {
				format!(" +{} more", holes.len() - 8)
			} else {
				String::new()
			};
			lines.push(format!("  holes({}): {}{extra}", holes.len(), coords.join(", ")));
		}
	}
	Value::String(lines.join("\n"))
}

fn compact_aabb_overlap_response(val: Value) -> Value {
	if !val.get("ok").and_then(Value::as_bool).unwrap_or(false) {
		return Value::String(format_error_with_hints(&val));
	}
	let path = val.get("path").and_then(Value::as_str).unwrap_or("Workspace");
	let checked = val.get("checkedCount").and_then(Value::as_u64).unwrap_or(0);
	let count = val.get("overlapCount").and_then(Value::as_u64).unwrap_or(0);
	let trunc = if val.get("truncated").and_then(Value::as_bool).unwrap_or(false) {
		" truncated"
	} else {
		""
	};
	let mut lines = vec![format!(
		"{} overlap path={path} checked={checked} overlaps={count}{trunc}",
		if count == 0 { "OK" } else { "WARN" }
	)];
	if let Some(pairs) = val.get("overlaps").and_then(Value::as_array) {
		for p in pairs.iter().take(15) {
			let a = p.get("a").and_then(Value::as_str).unwrap_or("?");
			let b = p.get("b").and_then(Value::as_str).unwrap_or("?");
			let depth = p
				.get("minPenetration")
				.or_else(|| p.get("depth"))
				.and_then(Value::as_f64)
				.unwrap_or(0.0);
			let vol = p.get("overlapVolume").and_then(Value::as_f64).unwrap_or(0.0);
			lines.push(format!("  {a} <-> {b} depth={depth:.2} vol={vol:.1}"));
		}
		if pairs.len() > 15 {
			lines.push(format!("  ... +{} more pairs", pairs.len() - 15));
		}
	}
	Value::String(lines.join("\n"))
}

fn compact_apply_lighting_response(val: Value) -> Value {
	if !val.get("ok").and_then(Value::as_bool).unwrap_or(false) {
		return Value::String(format_error_with_hints(&val));
	}
	let preset = val.get("preset").and_then(Value::as_str).unwrap_or("custom");
	let applied: Vec<&str> = val
		.get("applied")
		.and_then(Value::as_array)
		.map(|a| a.iter().filter_map(Value::as_str).collect())
		.unwrap_or_default();
	let mut head = format!("OK lighting preset={preset} applied=[{}]", applied.join(","));
	if let Some(l) = val.get("lighting") {
		let ct = l.get("clockTime").and_then(Value::as_f64).unwrap_or(0.0);
		let br = l.get("brightness").and_then(Value::as_f64).unwrap_or(0.0);
		let tech = l.get("technology").and_then(Value::as_str).unwrap_or("?");
		head.push_str(&format!(" | clock={ct:.1} bright={br:.2} tech={tech}"));
	}
	let mut lines = vec![head];
	if let Some(warns) = val.get("warnings").and_then(Value::as_array) {
		for w in warns.iter().take(5) {
			if let Some(s) = w.as_str() {
				lines.push(format!("  warn: {s}"));
			}
		}
	}
	Value::String(lines.join("\n"))
}

fn compact_terrain_response(val: Value) -> Value {
	if !val.get("ok").and_then(Value::as_bool).unwrap_or(false) {
		return Value::String(format_error_with_hints(&val));
	}
	let kind = val.get("kind").and_then(Value::as_str).unwrap_or("terrain");
	let len = val.get("totalLength").and_then(Value::as_f64).unwrap_or(0.0);
	let w = val.get("width").and_then(Value::as_f64).unwrap_or(0.0);
	let d = val.get("depth").and_then(Value::as_f64).unwrap_or(0.0);
	let c_mod = val.get("chunksModified").and_then(Value::as_u64).unwrap_or(0);
	let c_tot = val.get("chunksProcessed").and_then(Value::as_u64).unwrap_or(0);
	let vox = val.get("voxelsModified").and_then(Value::as_u64).unwrap_or(0);
	let mat = val
		.get("material")
		.or_else(|| val.get("bankMaterial"))
		.and_then(Value::as_str)
		.map(|m| format!(" mat={m}"))
		.unwrap_or_default();
	Value::String(format!(
		"OK terrain({kind}) len={len:.1} w={w:.1} d={d:.1} chunks={c_mod}/{c_tot} voxels={vox}{mat}"
	))
}

fn compact_snapshot_response(action: &str, val: Value) -> Value {
	if !val.get("ok").and_then(Value::as_bool).unwrap_or(true) {
		return Value::String(format_error_with_hints(&val));
	}
	if action.eq_ignore_ascii_case("list") {
		let snaps = val.get("snapshots").and_then(Value::as_array);
		let count = snaps.map_or(0, Vec::len);
		if count == 0 {
			return Value::String("snapshots: 0".into());
		}
		let mut lines = vec![format!("# snapshots ({count})")];
		if let Some(arr) = snaps {
			for s in arr.iter().take(20) {
				let name = s.get("name").and_then(Value::as_str).unwrap_or("?");
				let created = s.get("createdAt").and_then(Value::as_str).unwrap_or("");
				let cnt = s
					.get("pathCount")
					.or_else(|| s.get("count"))
					.and_then(Value::as_u64)
					.unwrap_or(0);
				lines.push(format!("  {name} | {cnt} paths | {created}"));
			}
			if arr.len() > 20 {
				lines.push(format!("  ... +{} more snapshots", arr.len() - 20));
			}
		}
		return Value::String(lines.join("\n"));
	}
	let name = val.get("name").and_then(Value::as_str).unwrap_or("?");
	let captured = val
		.get("capturedCount")
		.or_else(|| val.get("restoredCount"))
		.or_else(|| val.get("count"))
		.and_then(Value::as_u64)
		.unwrap_or(0);
	let skipped = val.get("skipped").and_then(Value::as_array).map_or(0, Vec::len);
	let mut lines = vec![format!(
		"OK snapshot({action}) name={name} items={captured} skipped={skipped}"
	)];
	if let Some(reasons) = val.get("skipReasons").and_then(Value::as_object) {
		let pairs: Vec<String> = reasons
			.iter()
			.take(5)
			.map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or("?")))
			.collect();
		if !pairs.is_empty() {
			lines.push(format!("  skipReasons: {}", pairs.join(" | ")));
		}
	}
	Value::String(lines.join("\n"))
}

fn compact_import_rbxmx_response(val: Value) -> Value {
	if !val.get("ok").and_then(Value::as_bool).unwrap_or(false) {
		return Value::String(format_error_with_hints(&val));
	}
	let imported_arr = val.get("imported").and_then(Value::as_array);
	let count = val
		.get("importedCount")
		.and_then(Value::as_u64)
		.unwrap_or_else(|| imported_arr.map_or(1, Vec::len) as u64);
	let failed = val.get("failedCount").and_then(Value::as_u64).unwrap_or(0);
	let parent = val.get("parent").and_then(Value::as_str).unwrap_or("?");
	let mut lines = vec![format!(
		"OK import-rbxmx imported={count} failed={failed} parent={parent}"
	)];
	if let Some(arr) = imported_arr {
		let names: Vec<&str> = arr
			.iter()
			.take(10)
			.filter_map(|v| {
				v.get("name")
					.or_else(|| v.get("path"))
					.and_then(Value::as_str)
					.or_else(|| v.as_str())
			})
			.collect();
		if !names.is_empty() {
			let extra = if arr.len() > 10 {
				format!(" (+{} more)", arr.len() - 10)
			} else {
				String::new()
			};
			lines.push(format!("  items: {}{extra}", names.join(", ")));
		}
	}
	Value::String(lines.join("\n"))
}

fn compact_simple_ok_response(label: &str, val: Value) -> Value {
	let ok = val.get("ok").and_then(Value::as_bool).unwrap_or(true);
	if !ok {
		return Value::String(format_error_with_hints(&val));
	}
	let mut parts = vec![format!("OK {label}")];
	for (key, tag) in [
		("project", "proj"),
		("dir", "dir"),
		("file", "file"),
		("output", "out"),
		("parent", "parent"),
		("instancePath", "inst"),
		("path", "path"),
		("direction", "dir"),
		("decision", "decision"),
		("port", "port"),
		("placeId", "place"),
		("gameId", "game"),
		("scriptCount", "scripts"),
		("pulledScripts", "scripts"),
		("studioConnected", "connected"),
		("switched", "switched"),
		("reused", "reused"),
	] {
		if let Some(v) = val.get(key) {
			if !v.is_null() {
				let s = match v {
					Value::String(st) if !st.is_empty() => st.clone(),
					Value::Bool(b) => b.to_string(),
					Value::Number(n) => n.to_string(),
					_ => continue,
				};
				parts.push(format!("{tag}={s}"));
			}
		}
	}
	Value::String(parts.join(" | "))
}

fn post_daemon_json(
	target: &client_util::TargetSession,
	endpoint: &str,
	body: &Value,
	timeout_ms: u64,
) -> Result<Value> {
	let client = client_util::shared_client();
	let resp = match client_util::with_headers_timeout(
		client.post(format!("{}/{endpoint}", target.address)).json(body),
		target,
		timeout_ms + 5000,
	)
	.send()
	{
		Ok(r) => r,
		Err(err) => {
			invalidate_target_cache();
			return Err(err.into());
		}
	};
	let text = resp.text()?;
	Ok(serde_json::from_str(&text).unwrap_or_else(|_| {
		json!({
			"ok": false,
			"error": text,
		})
	}))
}

fn dispatch_tool(name: &str, args: &Value, default_project: &mut Option<PathBuf>) -> Result<(Value, bool)> {
	// Latch explicit `project` into session default so subsequent calls can omit it
	if let Some(explicit_proj) = opt_str(args, "project") {
		let p = resolve_mcp_path(Path::new(&explicit_proj));
		if p.exists() {
			*default_project = Some(p);
		}
	}
	let project = opt_path(args, "project", default_project.as_ref());
	let session = opt_str(args, "session");
	let host = opt_str(args, "host");
	let port = opt_u16(args, "port");
	let auto_start = opt_bool(args, "autoStart").unwrap_or(true);

	match name {
		"polaris_status" => {
			let mut eff_project = project.clone();
			let mut eff_session = session.clone();
			let mut eff_host = host.clone();
			let mut eff_port = port;
			let workspace_arg = opt_str(args, "workspace").map(|s| resolve_mcp_path(Path::new(&s)));
			let scripts_only_default = opt_bool(args, "scriptsOnly").unwrap_or(true);
			if eff_session.is_none() && eff_host.is_none() && eff_port.is_none() {
				if let Ok(target) = resolve_target_or_autostart_with_options(
					eff_project.clone(),
					None,
					None,
					None,
					auto_start,
					workspace_arg,
					scripts_only_default,
					default_project,
				) {
					if let Some(proj_hdr) = target.project_header {
						eff_project = Some(PathBuf::from(proj_hdr));
					} else if eff_project.is_none() && project.is_some() {
						eff_project = default_project.clone();
					}
					if let Some(rest) = target
						.address
						.strip_prefix("http://")
						.or_else(|| target.address.strip_prefix("https://"))
					{
						if let Some((h, p_str)) = rest.rsplit_once(':') {
							if let Ok(p) = p_str.parse::<u16>() {
								eff_host = Some(h.to_owned());
								eff_port = Some(p);
							}
						}
					} else if let Some(sid) = target.session_id {
						eff_session = Some(sid);
					}
				}
			}
			let report = status::collect_status(eff_project, eff_session, eff_host, eff_port)?;
			let ok = report.ok;
			let compact = opt_bool(args, "compact").unwrap_or(true);
			let val = if compact {
				compact_status_text(&report)
			} else {
				serde_json::to_value(report)?
			};
			Ok((val, !ok))
		}
		"polaris_list" => {
			let include_dead = opt_bool(args, "includeDead").unwrap_or(false);
			let all: Vec<_> = sessions::get_all()?.into_iter().collect();
			let list: Vec<Value> = thread::scope(|scope| {
				let handles: Vec<_> = all
					.into_iter()
					.filter_map(|(id, s)| {
						let running = crate::util::process_exists(s.pid);
						if !running && !include_dead {
							return None;
						}
						Some(scope.spawn(move || {
							let address = s.get_address();
							let status = if running {
								address.as_ref().and_then(|addr| {
									client_util::fetch_daemon_status(&client_util::TargetSession {
										address: addr.clone(),
										project_header: None,
										session_id: Some(id.clone()),
										pid: Some(s.pid),
									})
								})
							} else {
								None
							};
							let mut obj = serde_json::Map::new();
							obj.insert("id".into(), json!(id));
							obj.insert("pid".into(), json!(s.pid));
							if let Some(p) = s.port {
								obj.insert("port".into(), json!(p));
							}
							if let Some(ref addr) = address {
								obj.insert("address".into(), json!(addr));
							}
							let multi_project = status
								.as_ref()
								.map(|st| st.multi_project)
								.unwrap_or(s.projects.len() > 1);
							if multi_project {
								obj.insert("multiProject".into(), json!(true));
								let count = status
									.as_ref()
									.filter(|st| st.route_count > 1)
									.map(|st| st.route_count)
									.unwrap_or(s.projects.len());
								obj.insert("routeCount".into(), json!(count));
							}
							if !s.projects.is_empty() {
								obj.insert("projects".into(), json!(s.projects));
							}
							if let Some(ref st) = status {
								let active_name = st.active_project.clone().or_else(|| {
									(!st.clients.is_empty() && !st.project_name.is_empty())
										.then(|| st.project_name.clone())
								});
								let active_path = st.active_project_path.clone().or_else(|| {
									(!st.clients.is_empty() && !st.project_path.is_empty())
										.then(|| st.project_path.clone())
								});
								if let Some(ref active) = active_name {
									obj.insert("activeProject".into(), json!(active));
									obj.insert("projectName".into(), json!(active));
								} else if !multi_project && !st.project_name.is_empty() {
									obj.insert("projectName".into(), json!(st.project_name));
								}
								if let Some(ref apath) = active_path {
									obj.insert("activeProjectPath".into(), json!(apath));
									obj.insert("project".into(), json!(apath));
								} else if !multi_project {
									if let Some(ref proj) = s.project {
										obj.insert("project".into(), json!(proj));
									}
								}
								if !st.workspace_clients.is_empty() {
									obj.insert("workspaceClients".into(), json!(st.workspace_clients));
								}
								obj.insert("healthy".into(), json!(true));
								obj.insert(
									"studioConnected".into(),
									json!(!st.clients.is_empty() || !st.workspace_clients.is_empty()),
								);
								if st.live_only {
									obj.insert("liveOnly".into(), json!(true));
								}
								if !st.clients.is_empty() {
									obj.insert("clients".into(), json!(st.clients));
								}
								if let Some(pid) = st.place_id {
									obj.insert("placeId".into(), json!(pid));
								}
								if let Some(gid) = st.game_id {
									obj.insert("gameId".into(), json!(gid));
								}
								obj.insert("studioMode".into(), json!(st.studio_mode));
							} else {
								if !multi_project {
									if let Some(ref proj) = s.project {
										obj.insert("project".into(), json!(proj));
									}
								}
								obj.insert("running".into(), json!(running));
								obj.insert("healthy".into(), json!(false));
								obj.insert("studioConnected".into(), json!(false));
							}
							Value::Object(obj)
						}))
					})
					.collect();

				handles.into_iter().filter_map(|h| h.join().ok()).collect()
			});
			let compact = opt_bool(args, "compact").unwrap_or(true);
			let val = if compact {
				compact_list_response(&list)
			} else {
				json!({ "ok": true, "sessions": list })
			};
			Ok((val, false))
		}
		"polaris_push" => {
			let target = resolve_target_or_autostart(project, session, host, port, auto_start, default_project)?;
			let mode = opt_str(args, "mode").unwrap_or_else(|| String::from("edit"));
			let verify_scope = opt_str(args, "verifyScope").unwrap_or_else(|| String::from("auto"));
			let raw = push::run_push_with_drift(
				&target,
				opt_bool(args, "scriptsOnly"),
				opt_bool(args, "validate").unwrap_or(true),
				opt_bool(args, "dryRun").unwrap_or(false),
				opt_bool(args, "force").unwrap_or(false),
				opt_bool(args, "failOnRemoteDrift").unwrap_or(true),
				opt_bool(args, "forceOverwrite").unwrap_or(false),
				&mode,
				&verify_scope,
				opt_timeout_ms(args, 15),
			)?;
			let ok = raw["ok"].as_bool().unwrap_or(false);
			let val = if opt_bool(args, "compact").unwrap_or(true) {
				compact_push_response(raw)
			} else {
				raw
			};
			Ok((val, !ok))
		}
		"polaris_pull" => {
			// Safe pull autoStart: if no daemon is running yet, always spawn with
			// `--no-initial-push --no-watch` so Studio can NEVER be overwritten before pull.
			let target = resolve_target_or_autostart_safe_pull(project, session, host, port, auto_start, default_project)?;
			let raw = pull::run_pull(
				&target,
				opt_bool(args, "scriptsOnly"),
				opt_bool(args, "dryRun").unwrap_or(false),
				opt_timeout_ms(args, 20),
			)?;
			let ok = raw["ok"].as_bool().unwrap_or(false);
			let val = if opt_bool(args, "compact").unwrap_or(true) {
				compact_pull_response(raw)
			} else {
				raw
			};
			Ok((val, !ok))
		}
		"polaris_diff" => {
			let target = resolve_target_or_autostart(project, session, host, port, auto_start, default_project)?;
			let include_visual = opt_bool(args, "includeVisual").unwrap_or(true);
			let raw = diff::run_diff_with_visual(
				&target,
				opt_bool(args, "scriptsOnly"),
				include_visual,
				opt_timeout_ms(args, 20),
			)?;
			let summary_only = opt_bool(args, "summaryOnly").unwrap_or(false);
			let max_items = opt_usize(args, "maxItems").unwrap_or(30).clamp(1, 300);
			let ok = raw["ok"].as_bool().unwrap_or(false);
			let val = if opt_bool(args, "compact").unwrap_or(true) {
				compact_diff_text(raw, summary_only, max_items)
			} else {
				cap_diff_response(raw, summary_only, max_items)
			};
			Ok((val, !ok))
		}
		"polaris_sync_file" => {
			let file = opt_str(args, "file").ok_or_else(|| anyhow::anyhow!("Missing required argument 'file'"))?;
			let file_path = resolve_mcp_path_in_context(Path::new(&file), project.as_deref(), false);
			let target = resolve_target_or_autostart(project, session, host, port, auto_start, default_project)?;
			let raw = sync_file::run_sync_file_with_drift(
				&target,
				file_path,
				opt_str(args, "direction").as_deref().unwrap_or("push"),
				opt_str(args, "expectedHash"),
				opt_bool(args, "force").unwrap_or(false),
				opt_bool(args, "failOnRemoteDrift").unwrap_or(true),
				opt_bool(args, "forceOverwrite").unwrap_or(false),
				opt_bool(args, "validate").unwrap_or(true),
				opt_timeout_ms(args, 15),
			)?;
			let ok = raw["ok"].as_bool().unwrap_or(false);
			let val = if opt_bool(args, "compact").unwrap_or(true) {
				compact_simple_ok_response("sync-file", raw)
			} else {
				raw
			};
			Ok((val, !ok))
		}
		"polaris_sync_files" => {
			// Accept either `files: [...]` or singular `file: "..."` (with optional `expectedHash`)
			let mut files = opt_str_list(args, "files").unwrap_or_default();
			if files.is_empty() {
				if let Some(single) = opt_str(args, "file") {
					files.push(single);
				}
			}
			if files.is_empty() {
				anyhow::bail!("Missing required argument 'files' (or 'file')");
			}
			let resolved_files: Vec<PathBuf> = files
				.iter()
				.map(|f| resolve_mcp_path_in_context(Path::new(f), project.as_deref(), false))
				.collect();
			let target = resolve_target_or_autostart(project, session, host, port, auto_start, default_project)?;
			let fail_on_remote_drift = opt_bool(args, "failOnRemoteDrift").unwrap_or(true);
			let force_overwrite = opt_bool(args, "forceOverwrite").unwrap_or(false);
			if resolved_files.len() == 1 && opt_str(args, "expectedHash").is_some() {
				let val = sync_file::run_sync_file_with_drift(
					&target,
					resolved_files[0].clone(),
					opt_str(args, "direction").as_deref().unwrap_or("push"),
					opt_str(args, "expectedHash"),
					opt_bool(args, "force").unwrap_or(false),
					fail_on_remote_drift,
					force_overwrite,
					opt_bool(args, "validate").unwrap_or(true),
					opt_timeout_ms(args, 15),
				)?;
				let ok = val["ok"].as_bool().unwrap_or(false);
				return Ok((val, !ok));
			}
			let files_payload: Vec<String> = resolved_files
				.into_iter()
				.map(|p| p.to_string_lossy().into_owned())
				.collect();
			let timeout_ms = opt_timeout_ms(args, 20);
			let body = json!({
				"files": files_payload,
				"direction": opt_str(args, "direction").unwrap_or_else(|| String::from("push")),
				"force": opt_bool(args, "force").unwrap_or(false),
				"failOnRemoteDrift": fail_on_remote_drift,
				"forceOverwrite": force_overwrite,
				"validate": opt_bool(args, "validate").unwrap_or(true),
				"timeoutMs": timeout_ms,
			});
			let raw = post_daemon_json(&target, "sync-files", &body, timeout_ms)?;
			let ok = raw["ok"].as_bool().unwrap_or(false);
			let val = if opt_bool(args, "compact").unwrap_or(true) {
				compact_sync_files_response(raw)
			} else {
				raw
			};
			Ok((val, !ok))
		}
		"polaris_exec" => {
			let code = opt_str(args, "code").ok_or_else(|| anyhow::anyhow!("Missing required argument 'code'"))?;
			let mode = opt_str(args, "mode").unwrap_or_else(|| String::from("edit"));
			let target = resolve_target_or_autostart(project, session, host, port, auto_start, default_project)?;
			let res = exec::run_exec_with_rollback(
				&target,
				&code,
				&mode,
				opt_timeout_ms(args, 15),
				true,
				opt_bool(args, "validate").unwrap_or(true),
				false,
				opt_bool(args, "rollback").unwrap_or(false),
			)?;
			let ok = res.ok;
			let max_logs = opt_usize(args, "maxLogs").unwrap_or(25).clamp(1, 250);
			let max_chars = opt_usize(args, "maxChars").unwrap_or(4000).clamp(256, 32_000);
			let capped = cap_exec_response(serde_json::to_value(res)?, max_logs, max_chars);
			let val = if opt_bool(args, "compact").unwrap_or(true) {
				compact_exec_response(capped)
			} else {
				capped
			};
			Ok((val, !ok))
		}
		"polaris_search" => {
			let target = resolve_target_or_autostart(project, session, host, port, auto_start, default_project)?;
			let timeout_ms = opt_timeout_ms(args, 15);
			let body = json!({
				"query": opt_str(args, "query"),
				"path": opt_str(args, "path").unwrap_or_else(|| String::from("game")),
				"classFilter": opt_str_list(args, "classFilter"),
				"tag": opt_str(args, "tag"),
				"inSource": opt_bool(args, "inSource").unwrap_or(false),
				"caseSensitive": opt_bool(args, "caseSensitive").unwrap_or(false),
				"maxResults": opt_usize(args, "maxResults").unwrap_or(30).clamp(1, 150),
				"mode": opt_str(args, "mode").unwrap_or_else(|| String::from("edit")),
				"timeoutMs": timeout_ms,
			});
			let raw = post_daemon_json(&target, "search", &body, timeout_ms)?;
			let ok = raw["ok"].as_bool().unwrap_or(false);
			let val = if opt_bool(args, "compact").unwrap_or(true) {
				compact_search_response(raw)
			} else {
				raw
			};
			Ok((val, !ok))
		}
		"polaris_set_props" => {
			let path = opt_str(args, "path").unwrap_or_default();
			let ops = args.get("ops").cloned();
			if path.is_empty() && ops.as_ref().and_then(Value::as_array).is_none_or(Vec::is_empty) {
				anyhow::bail!("Provide either 'path' or a non-empty 'ops' array");
			}
			let target = resolve_target_or_autostart(project, session, host, port, auto_start, default_project)?;
			let timeout_ms = opt_timeout_ms(args, 15);
			let body = json!({
				"path": path,
				"properties": args.get("properties").cloned(),
				"attributes": args.get("attributes").cloned(),
				"tagsAdd": opt_str_list(args, "tagsAdd"),
				"tagsRemove": opt_str_list(args, "tagsRemove"),
				"ops": ops,
				"mode": opt_str(args, "mode").unwrap_or_else(|| String::from("edit")),
				"timeoutMs": timeout_ms,
			});
			let raw = post_daemon_json(&target, "set-props", &body, timeout_ms)?;
			let ok = raw["ok"].as_bool().unwrap_or(false);
			let val = if opt_bool(args, "compact").unwrap_or(true) {
				compact_set_props_response(raw)
			} else {
				raw
			};
			Ok((val, !ok))
		}
		"polaris_project_map" => {
			let scripts_only = opt_bool(args, "scriptsOnly").unwrap_or(true);
			let filter = opt_str(args, "filter");
			let max_entries = opt_usize(args, "maxEntries").unwrap_or(60).clamp(1, 500);
			let compact = opt_bool(args, "compact").unwrap_or(true);
			let project_path = client_util::resolve_optional_project(project.clone());

			// Fast path: read from active daemon in ~2ms without touching disk (properly URL-encoded)
			if let Ok(target) = client_util::resolve_target(project_path.as_deref(), session, host, port) {
				let client = client_util::shared_client();
				let mut params: Vec<(&str, String)> = vec![
					("scriptsOnly", scripts_only.to_string()),
					("maxEntries", max_entries.to_string()),
					("compact", compact.to_string()),
				];
				if let Some(ref f) = filter {
					params.push(("filter", f.clone()));
				}
				let req = client.get(format!("{}/project-map", target.address)).query(&params);
				if let Ok(resp) = client_util::with_headers_timeout(req, &target, 3000).send() {
					if resp.status().is_success() {
						if let Ok(val) = resp.json::<Value>() {
							let out = if compact { compact_project_map_text(val) } else { val };
							return Ok((out, false));
						}
					}
				}
			}

			// Offline fallback: build project tree directly from disk
			let resolved = project::resolve(project.unwrap_or_default())?;
			if !resolved.exists() {
				anyhow::bail!("Project file not found: {}", resolved.display());
			}
			let proj = Project::load(&resolved)?;
			let core = crate::core::Core::new(proj, false)?;
			let val = core.collect_project_map(scripts_only, filter.as_deref(), max_entries, compact);
			let out = if compact { compact_project_map_text(val) } else { val };
			Ok((out, false))
		}
		"polaris_tree" => {
			let target = resolve_target_or_autostart(project, session, host, port, auto_start, default_project)?;
			let timeout_ms = opt_timeout_ms(args, 15);
			let bounds = opt_bool(args, "bounds").unwrap_or(false);
			let body = json!({
				"path": opt_str(args, "path").unwrap_or_else(|| String::from("game")),
				"depth": opt_usize(args, "depth").unwrap_or(2).clamp(0, 6),
				"classFilter": opt_str_list(args, "classFilter"),
				"maxNodes": opt_usize(args, "maxNodes").unwrap_or(60).clamp(1, 250),
				"maxChildren": opt_usize(args, "maxChildren").unwrap_or(24).clamp(4, 100),
				"scriptsOnly": opt_bool(args, "scriptsOnly").unwrap_or(false),
				"bounds": bounds,
				"mode": opt_str(args, "mode").unwrap_or_else(|| String::from("edit")),
				"timeoutMs": timeout_ms,
			});
			let raw = post_daemon_json(&target, "tree", &body, timeout_ms)?;
			let ok = raw["ok"].as_bool().unwrap_or(false);
			// Always return compact plain text by default (including bounds=true); pass compact=false for raw JSON.
			let use_compact = opt_bool(args, "compact").unwrap_or(true);
			let val = if use_compact { compact_tree_response(raw) } else { raw };
			Ok((val, !ok))
		}
		"polaris_inspect" => {
			let path = opt_str(args, "path").unwrap_or_default();
			let paths = opt_str_list(args, "paths").filter(|v| !v.is_empty());
			if path.is_empty() && paths.is_none() {
				anyhow::bail!("Provide either 'path' (or '@selection') or a non-empty 'paths' array");
			}
			let target = resolve_target_or_autostart(project, session, host, port, auto_start, default_project)?;
			let timeout_ms = opt_timeout_ms(args, 15);
			let body = json!({
				"path": path,
				"paths": paths,
				"properties": opt_str_list(args, "properties"),
				"includeSource": opt_bool(args, "includeSource").unwrap_or(false),
				"includeChildren": opt_bool(args, "includeChildren").unwrap_or(false),
				"startLine": opt_usize(args, "startLine"),
				"endLine": opt_usize(args, "endLine"),
				"aroundLine": opt_usize(args, "aroundLine"),
				"contextLines": opt_usize(args, "contextLines"),
				"mode": opt_str(args, "mode").unwrap_or_else(|| String::from("edit")),
				"timeoutMs": timeout_ms,
			});
			let raw = post_daemon_json(&target, "inspect", &body, timeout_ms)?;
			let ok = raw["ok"].as_bool().unwrap_or(false);
			let val = if opt_bool(args, "compact").unwrap_or(true) {
				compact_inspect_response(raw)
			} else {
				raw
			};
			Ok((val, !ok))
		}
		"polaris_logs" => {
			let target = resolve_target_or_autostart(project, session, host, port, auto_start, default_project)?;
			let timeout_ms = opt_timeout_ms(args, 10);
			let body = json!({
				"level": opt_str(args, "level").unwrap_or_else(|| String::from("warn")),
				"limit": opt_usize(args, "limit").unwrap_or(25).clamp(1, 200),
				"contains": opt_str(args, "contains"),
				"clear": opt_bool(args, "clear").unwrap_or(false),
				"mode": opt_str(args, "mode").unwrap_or_else(|| String::from("edit")),
				"timeoutMs": timeout_ms,
			});
			let mut raw = post_daemon_json(&target, "logs", &body, timeout_ms)?;
			sanitize_logs_payload(&mut raw);
			let ok = raw["ok"].as_bool().unwrap_or(false);
			let val = if opt_bool(args, "compact").unwrap_or(true) {
				compact_logs_response(raw)
			} else {
				raw
			};
			Ok((val, !ok))
		}
		"polaris_check" => {
			let typecheck = opt_bool(args, "typecheck").unwrap_or(false);
			let lint_traps = opt_bool(args, "lintTraps").unwrap_or(false);
			let fail_on_traps = opt_bool(args, "failOnTraps").unwrap_or(false);
			let target = opt_str(args, "target")
				.map(|s| resolve_mcp_path(Path::new(&s)))
				.or(project);
			let proj_hint = target.as_deref().or(default_project.as_deref());
			let sourcemap =
				opt_str(args, "sourcemap").map(|s| resolve_mcp_path_in_context(Path::new(&s), proj_hint, false));
			let update_baseline = opt_bool(args, "updateBaseline").unwrap_or(false);
			let filter = check::TypecheckFilter {
				changed_only: opt_bool(args, "changedOnly").unwrap_or(false),
				base_ref: opt_str(args, "baseRef"),
				baseline: opt_str(args, "baseline")
					.map(|s| resolve_mcp_path_in_context(Path::new(&s), proj_hint, update_baseline)),
				update_baseline,
			};
			let files_vec: Option<Vec<PathBuf>> = opt_str_list(args, "files").filter(|v| !v.is_empty()).map(|v| {
				v.into_iter()
					.map(|s| resolve_mcp_path_in_context(Path::new(&s), proj_hint, false))
					.collect()
			});
			let use_daemon = opt_bool(args, "useDaemon").unwrap_or(true);
			let report = check::run_check_filtered(
				target,
				files_vec.as_deref(),
				use_daemon,
				typecheck || filter.update_baseline,
				sourcemap,
				lint_traps,
				fail_on_traps,
				&filter,
			)?;
			let ok = report.ok;
			let val = if opt_bool(args, "compact").unwrap_or(true) {
				compact_check_text(&report)
			} else {
				serde_json::to_value(report)?
			};
			Ok((val, !ok))
		}
		"polaris_audit_assets" => {
			let resolve_images = opt_bool(args, "resolveImages").unwrap_or(false);
			let report = audit_assets::run_audit(
				project,
				opt_bool(args, "studio").unwrap_or(false),
				resolve_images,
				opt_timeout_ms(args, 30),
				session,
				host,
				port,
			)?;
			let ok = report.ok;
			let include_refs = opt_bool(args, "includeReferences").unwrap_or(false);
			let max_issues = opt_usize(args, "maxIssues").unwrap_or(50).clamp(1, 500);
			let include_ok_checks = opt_bool(args, "includeOkChecks").unwrap_or(false);

			let val = if include_refs {
				serde_json::to_value(report)?
			} else {
				let total_issues = report.issues.len();
				let capped_issues: Vec<_> = report.issues.into_iter().take(max_issues).collect();
				let studio_checks: Vec<_> = if include_ok_checks {
					report.studio_checks
				} else {
					report.studio_checks.into_iter().filter(|c| !c.ok).collect()
				};
				let mut obj = serde_json::Map::new();
				obj.insert("ok".into(), json!(report.ok));
				obj.insert("totalReferences".into(), json!(report.total_references));
				obj.insert("uniqueAssetCount".into(), json!(report.unique_asset_ids.len()));
				obj.insert("issueCount".into(), json!(report.issue_count));
				obj.insert("errorCount".into(), json!(report.error_count));
				obj.insert("warningCount".into(), json!(report.warning_count));
				obj.insert("issues".into(), json!(capped_issues));
				if total_issues > max_issues {
					obj.insert("issuesTruncated".into(), json!(total_issues - max_issues));
				}
				if !studio_checks.is_empty() {
					obj.insert("studioChecks".into(), json!(studio_checks));
				}
				if !report.resolved_images.is_empty() {
					obj.insert("resolvedImages".into(), json!(report.resolved_images));
				}
				Value::Object(obj)
			};
			let final_val = if !include_refs && opt_bool(args, "compact").unwrap_or(true) {
				compact_audit_assets_response(val)
			} else {
				val
			};
			Ok((final_val, !ok))
		}
		"polaris_resolve_assets" => {
			let target = resolve_target_or_autostart(project, session, host, port, auto_start, default_project)?;
			let path = opt_str(args, "path");
			let from_json = opt_str(args, "fromJson").map(|s| resolve_mcp_path(Path::new(&s)));
			let write_back = opt_bool(args, "write").unwrap_or(false);
			let fix = opt_bool(args, "fix").unwrap_or(false);
			let check_all = opt_bool(args, "checkAll").unwrap_or(false);
			let timeout_ms = opt_timeout_ms(args, 30);
			let raw = if let Some(ref json_path) = from_json {
				resolve_assets::run_resolve_assets_from_json(&target, json_path, write_back, timeout_ms)?
			} else {
				let ids: Vec<u64> = args
					.get("ids")
					.and_then(Value::as_array)
					.map(|arr| {
						arr.iter()
							.filter_map(|v| {
								v.as_u64()
									.filter(|&n| n > 0)
									.or_else(|| v.as_str().and_then(resolve_assets::parse_id_arg))
							})
							.collect()
					})
					.unwrap_or_default();
				resolve_assets::run_resolve_assets(&target, path.as_deref(), &ids, fix, check_all, timeout_ms)?
			};
			let exec_ok = raw.get("ok").and_then(Value::as_bool).unwrap_or(false)
				&& raw.get("error").is_none()
				&& raw.get("errorCode").is_none();
			let val = if opt_bool(args, "compact").unwrap_or(true) {
				compact_resolve_assets_response(raw)
			} else {
				raw
			};
			Ok((val, !exec_ok))
		}
		"polaris_install_mesh" => {
			let mesh_id =
				opt_str(args, "meshId").ok_or_else(|| anyhow::anyhow!("Missing required argument 'meshId'"))?;
			let target = resolve_target_or_autostart(project, session, host, port, auto_start, default_project)?;
			let timeout_ms = opt_timeout_ms(args, 30);
			let mut body = json!({
				"meshId": mesh_id,
				"mode": opt_str(args, "mode").unwrap_or_else(|| String::from("edit")),
				"timeoutMs": timeout_ms,
				"replace": opt_bool(args, "replace").unwrap_or(false),
			});
			for key in [
				"parent",
				"name",
				"position",
				"rotation",
				"size",
				"scale",
				"anchored",
				"canCollide",
				"collisionFidelity",
				"renderFidelity",
				"surfaceAppearanceTemplate",
				"pbr",
				"placements",
				"snapToGround",
				"embedDepth",
				"maxSlopeDeg",
				"alignToNormal",
				"groundPaths",
				"ignorePaths",
				"ignoreWater",
				"respectCanCollide",
				"rayStartY",
				"rayLength",
				"yieldEvery",
			] {
				if let Some(v) = args.get(key) {
					if !v.is_null() {
						body[key] = v.clone();
					}
				}
			}
			let raw = post_daemon_json(&target, "install-mesh", &body, timeout_ms)?;
			let ok = raw["ok"].as_bool().unwrap_or(false);
			let val = if opt_bool(args, "compact").unwrap_or(true) {
				compact_install_mesh_response(raw)
			} else {
				raw
			};
			Ok((val, !ok))
		}
		"polaris_raycast_audit" => {
			let target = resolve_target_or_autostart(project, session, host, port, auto_start, default_project)?;
			let timeout_ms = opt_timeout_ms(args, 30);
			let mut body = json!({
				"mode": opt_str(args, "mode").unwrap_or_else(|| String::from("edit")),
				"timeoutMs": timeout_ms,
				"ignoreWater": opt_bool(args, "ignoreWater").unwrap_or(false),
			});
			for key in [
				"path",
				"minX",
				"maxX",
				"minZ",
				"maxZ",
				"startY",
				"rayLength",
				"step",
				"maxSamples",
				"filterPath",
				"ignorePaths",
			] {
				if let Some(v) = args.get(key) {
					if !v.is_null() {
						body[key] = v.clone();
					}
				}
			}
			let raw = post_daemon_json(&target, "raycast-audit", &body, timeout_ms)?;
			let ok = raw["ok"].as_bool().unwrap_or(false);
			let val = if opt_bool(args, "compact").unwrap_or(true) {
				compact_raycast_audit_response(raw)
			} else {
				raw
			};
			Ok((val, !ok))
		}
		"polaris_aabb_overlap" => {
			let target = resolve_target_or_autostart(project, session, host, port, auto_start, default_project)?;
			let timeout_ms = opt_timeout_ms(args, 30);
			let mut body = json!({
				"execMode": opt_str(args, "execMode").unwrap_or_else(|| String::from("edit")),
				"timeoutMs": timeout_ms,
			});
			for key in ["path", "mode", "minOverlap", "maxPairs", "ignoreNames"] {
				if let Some(v) = args.get(key) {
					if !v.is_null() {
						body[key] = v.clone();
					}
				}
			}
			let raw = post_daemon_json(&target, "aabb-overlap", &body, timeout_ms)?;
			let ok = raw["ok"].as_bool().unwrap_or(false);
			let val = if opt_bool(args, "compact").unwrap_or(true) {
				compact_aabb_overlap_response(raw)
			} else {
				raw
			};
			Ok((val, !ok))
		}
		"polaris_apply_lighting" => {
			let target = resolve_target_or_autostart(project, session, host, port, auto_start, default_project)?;
			let timeout_ms = opt_timeout_ms(args, 15);
			let mut body = json!({
				"mode": opt_str(args, "mode").unwrap_or_else(|| String::from("edit")),
				"timeoutMs": timeout_ms,
				"clearExistingEffects": opt_bool(args, "clearExistingEffects").unwrap_or(false),
			});
			for key in [
				"preset",
				"lighting",
				"atmosphere",
				"bloom",
				"sunRays",
				"colorCorrection",
				"sky",
			] {
				if let Some(v) = args.get(key) {
					if !v.is_null() {
						body[key] = v.clone();
					}
				}
			}
			let raw = post_daemon_json(&target, "apply-lighting", &body, timeout_ms)?;
			let ok = raw["ok"].as_bool().unwrap_or(false);
			let val = if opt_bool(args, "compact").unwrap_or(true) {
				compact_apply_lighting_response(raw)
			} else {
				raw
			};
			Ok((val, !ok))
		}
		"polaris_terrain_river" => {
			let points = args
				.get("points")
				.and_then(Value::as_array)
				.filter(|a| a.len() >= 2)
				.cloned()
				.ok_or_else(|| anyhow::anyhow!("Missing required 'points' array with at least 2 waypoints"))?;
			let target = resolve_target_or_autostart(project, session, host, port, auto_start, default_project)?;
			let timeout_ms = opt_timeout_ms(args, 60);
			let mut body = json!({
				"points": points,
				"mode": opt_str(args, "mode").unwrap_or_else(|| String::from("edit")),
				"timeoutMs": timeout_ms,
			});
			for key in [
				"width",
				"depth",
				"bankWidth",
				"bankMaterial",
				"bedMaterial",
				"waterSurfaceOffset",
				"waterColor",
				"waterTransparency",
				"waterWaveSize",
				"waterWaveSpeed",
				"waterReflectance",
				"snapToTerrain",
			] {
				if let Some(v) = args.get(key) {
					if !v.is_null() {
						body[key] = v.clone();
					}
				}
			}
			let raw = post_daemon_json(&target, "terrain-river", &body, timeout_ms)?;
			let ok = raw["ok"].as_bool().unwrap_or(false);
			let val = if opt_bool(args, "compact").unwrap_or(true) {
				compact_terrain_response(raw)
			} else {
				raw
			};
			Ok((val, !ok))
		}
		"polaris_terrain_path" => {
			let points = args
				.get("points")
				.and_then(Value::as_array)
				.filter(|a| a.len() >= 2)
				.cloned()
				.ok_or_else(|| anyhow::anyhow!("Missing required 'points' array with at least 2 waypoints"))?;
			let target = resolve_target_or_autostart(project, session, host, port, auto_start, default_project)?;
			let timeout_ms = opt_timeout_ms(args, 60);
			let mut body = json!({
				"points": points,
				"mode": opt_str(args, "mode").unwrap_or_else(|| String::from("edit")),
				"timeoutMs": timeout_ms,
			});
			for key in [
				"width",
				"depth",
				"material",
				"bankMaterial",
				"borderMaterial",
				"borderWidth",
				"snapToTerrain",
				"flatten",
				"clearAbove",
			] {
				if let Some(v) = args.get(key) {
					if !v.is_null() {
						body[key] = v.clone();
					}
				}
			}
			let raw = post_daemon_json(&target, "terrain-path", &body, timeout_ms)?;
			let ok = raw["ok"].as_bool().unwrap_or(false);
			let val = if opt_bool(args, "compact").unwrap_or(true) {
				compact_terrain_response(raw)
			} else {
				raw
			};
			Ok((val, !ok))
		}
		"polaris_diagnose" => {
			let target = resolve_target_or_autostart(project, session, host, port, auto_start, default_project)?;
			let timeout_ms = opt_timeout_ms(args, 20);
			let body = json!({
				"scope": opt_str(args, "scope").unwrap_or_else(|| String::from("all")),
				"path": opt_str(args, "path"),
				"maxIssues": opt_usize(args, "maxIssues").unwrap_or(25).clamp(1, 100),
				"mode": opt_str(args, "mode").unwrap_or_else(|| String::from("edit")),
				"timeoutMs": timeout_ms,
			});
			let raw = post_daemon_json(&target, "diagnose", &body, timeout_ms)?;
			let ok = raw["ok"].as_bool().unwrap_or(false);
			let val = if opt_bool(args, "compact").unwrap_or(true) {
				compact_diagnose_response(raw)
			} else {
				raw
			};
			Ok((val, !ok))
		}
		"polaris_batch" => {
			let queries = args
				.get("queries")
				.and_then(Value::as_array)
				.filter(|a| !a.is_empty())
				.cloned()
				.ok_or_else(|| anyhow::anyhow!("Provide a non-empty 'queries' array (1..10 items)"))?;
			let target = resolve_target_or_autostart(project, session, host, port, auto_start, default_project)?;
			let timeout_ms = opt_timeout_ms(args, 20);
			let body = json!({
				"queries": queries,
				"mode": opt_str(args, "mode").unwrap_or_else(|| String::from("edit")),
				"timeoutMs": timeout_ms,
			});
			let raw = post_daemon_json(&target, "batch", &body, timeout_ms)?;
			let ok = raw["ok"].as_bool().unwrap_or(false);
			let val = if opt_bool(args, "compact").unwrap_or(true) {
				compact_batch_response(raw)
			} else {
				raw
			};
			Ok((val, !ok))
		}
		"polaris_consent" => {
			invalidate_target_cache();
			let target = resolve_target_or_autostart(project, session, host, port, false, default_project)?;
			let decision = opt_str(args, "decision");
			let raw = consent::run_consent(&target, decision.as_deref())?;
			let val = if opt_bool(args, "compact").unwrap_or(true) {
				compact_simple_ok_response("consent", raw)
			} else {
				raw
			};
			Ok((val, false))
		}
		"polaris_pull_instance" => {
			let instance_path = opt_str(args, "instancePath")
				.ok_or_else(|| anyhow::anyhow!("Missing required argument 'instancePath'"))?;
			let output =
				opt_str(args, "output").ok_or_else(|| anyhow::anyhow!("Missing required argument 'output'"))?;
			let output_path = resolve_mcp_path_in_context(Path::new(&output), project.as_deref(), true);
			let target = resolve_target_or_autostart(project, session, host, port, auto_start, default_project)?;
			let raw = pull_instance::run_pull_instance(&target, &instance_path, output_path, opt_timeout_ms(args, 30))?;
			let ok = raw["ok"].as_bool().unwrap_or(false);
			let val = if opt_bool(args, "compact").unwrap_or(true) {
				compact_simple_ok_response("pull-instance", raw)
			} else {
				raw
			};
			Ok((val, !ok))
		}
		"polaris_push_instance" => {
			let file = opt_str(args, "file").ok_or_else(|| anyhow::anyhow!("Missing required argument 'file'"))?;
			let file_path = resolve_mcp_path_in_context(Path::new(&file), project.as_deref(), false);
			let parent =
				opt_str(args, "parent").ok_or_else(|| anyhow::anyhow!("Missing required argument 'parent'"))?;
			let replace = opt_bool(args, "replace").unwrap_or(true);
			let name = opt_str(args, "name");
			let target = resolve_target_or_autostart(project, session, host, port, auto_start, default_project)?;
			let raw =
				push_instance::run_push_instance(&target, file_path, &parent, replace, name, opt_timeout_ms(args, 30))?;
			let ok = raw["ok"].as_bool().unwrap_or(false);
			let val = if opt_bool(args, "compact").unwrap_or(true) {
				compact_simple_ok_response("push-instance", raw)
			} else {
				raw
			};
			Ok((val, !ok))
		}
		"polaris_save" => {
			let target = resolve_target_or_autostart(project, session, host, port, auto_start, default_project)?;
			let notes = opt_str(args, "notes");
			let allow_shortcut = opt_bool(args, "allowShortcut").unwrap_or(true);
			let raw = save::run_save(&target, notes.as_deref(), allow_shortcut, opt_timeout_ms(args, 20))?;
			let ok = raw["ok"].as_bool().unwrap_or(false);
			let val = if opt_bool(args, "compact").unwrap_or(true) {
				compact_save_response(raw)
			} else {
				raw
			};
			Ok((val, !ok))
		}
		"polaris_smoke_play" => {
			let target = resolve_target_or_autostart(project, session, host, port, auto_start, default_project)?;
			let opts = smoke_play::SmokePlayOptions {
				duration_sec: args.get("duration").and_then(Value::as_f64).unwrap_or(3.0),
				void_y: args.get("voidY").and_then(Value::as_f64).unwrap_or(-50.0),
				boot_timeout_sec: opt_u64(args, "bootTimeout").unwrap_or(30),
				stop_timeout_sec: opt_u64(args, "stopTimeout").unwrap_or(8),
				require_player: opt_bool(args, "requirePlayer").unwrap_or(true),
				client_probe: opt_str(args, "clientProbe"),
				server_probe: opt_str(args, "serverProbe"),
				check_ui: opt_bool(args, "checkUi").unwrap_or(false),
				trigger: opt_str(args, "trigger"),
				trigger_mode: opt_str(args, "triggerMode").unwrap_or_else(|| String::from("client")),
				trigger_wait_sec: args.get("triggerWait").and_then(Value::as_f64).unwrap_or(0.5),
			};
			let raw = smoke_play::run_smoke_play(&target, &opts)?;
			let ok = raw["ok"].as_bool().unwrap_or(false);
			let val = if opt_bool(args, "compact").unwrap_or(true) {
				compact_smoke_play_response(&raw)
			} else {
				raw
			};
			Ok((val, !ok))
		}
		"polaris_ship" => {
			let proj_for_check = project.clone().or_else(|| default_project.clone());
			let ship_baseline = opt_str(args, "baseline")
				.map(|s| resolve_mcp_path_in_context(Path::new(&s), proj_for_check.as_deref(), false));
			let target = resolve_target_or_autostart(project, session, host, port, auto_start, default_project)?;
			let opts = ship::ShipOptions {
				project: proj_for_check,
				typecheck: opt_bool(args, "typecheck").unwrap_or(false),
				changed_only: opt_bool(args, "changedOnly").unwrap_or(false),
				base_ref: opt_str(args, "baseRef"),
				baseline: ship_baseline,
				lint_traps: opt_bool(args, "lintTraps").unwrap_or(true),
				fail_on_traps: opt_bool(args, "failOnTraps").unwrap_or(false),
				scripts_only: opt_bool(args, "scriptsOnly").unwrap_or(true),
				fail_on_remote_drift: opt_bool(args, "failOnRemoteDrift").unwrap_or(true),
				force_overwrite: opt_bool(args, "forceOverwrite").unwrap_or(false),
				verify_scope: opt_str(args, "verifyScope").unwrap_or_else(|| String::from("auto")),
				push_timeout_ms: opt_timeout_ms(args, 15),
				smoke_duration: args
					.get("smokeDuration")
					.or_else(|| args.get("duration"))
					.and_then(Value::as_f64)
					.unwrap_or(3.0),
				boot_timeout_sec: opt_u64(args, "bootTimeout").unwrap_or(30),
				check_ui: opt_bool(args, "checkUi").unwrap_or(false),
				check_assets: opt_bool(args, "checkAssets").unwrap_or(false),
				client_probe: opt_str(args, "clientProbe"),
				server_probe: opt_str(args, "serverProbe"),
				trigger: opt_str(args, "trigger"),
				trigger_mode: opt_str(args, "triggerMode").unwrap_or_else(|| String::from("client")),
				trigger_wait: args.get("triggerWait").and_then(Value::as_f64).unwrap_or(0.5),
				void_y: args.get("voidY").and_then(Value::as_f64).unwrap_or(-50.0),
				require_player: opt_bool(args, "requirePlayer").unwrap_or(true),
				skip_smoke: opt_bool(args, "skipSmoke").unwrap_or(false),
			};
			let raw = ship::run_ship(&target, &opts)?;
			let ok = raw["ok"].as_bool().unwrap_or(false);
			let val = if opt_bool(args, "compact").unwrap_or(true) {
				compact_ship_response(raw)
			} else {
				raw
			};
			Ok((val, !ok))
		}
		"polaris_snapshot" => {
			let action = opt_str(args, "action").unwrap_or_else(|| String::from("create"));
			let dir =
				opt_str(args, "dir").map(|s| resolve_mcp_path_in_context(Path::new(&s), project.as_deref(), true));
			let resolved_proj =
				client_util::resolve_optional_project(project.clone().or_else(|| default_project.clone()));
			let snap_root = snapshot::resolve_snapshots_root(dir, resolved_proj.as_deref())?;
			let use_compact = opt_bool(args, "compact").unwrap_or(true);
			match action.to_ascii_lowercase().as_str() {
				"list" => {
					let raw = snapshot::run_snapshot_list(&snap_root)?;
					let val = if use_compact {
						compact_snapshot_response("list", raw)
					} else {
						raw
					};
					Ok((val, false))
				}
				"create" => {
					let target =
						resolve_target_or_autostart(project, session, host, port, auto_start, default_project)?;
					let name = opt_str(args, "name");
					let paths = opt_str_list(args, "paths").unwrap_or_default();
					let include = opt_str_list(args, "include").unwrap_or_default();
					let raw = snapshot::run_snapshot_create_with_include(&target, name, paths, include, &snap_root)?;
					let ok = raw["ok"].as_bool().unwrap_or(false);
					let val = if use_compact {
						compact_snapshot_response("create", raw)
					} else {
						raw
					};
					Ok((val, !ok))
				}
				"restore" => {
					let selector = opt_str(args, "name")
						.or_else(|| opt_str(args, "snapshot"))
						.unwrap_or_else(|| String::from("latest"));
					let paths = opt_str_list(args, "paths").unwrap_or_default();
					let replace = opt_bool(args, "replace").unwrap_or(true);
					let target =
						resolve_target_or_autostart(project, session, host, port, auto_start, default_project)?;
					let raw = snapshot::run_snapshot_restore(&target, &selector, &paths, replace, &snap_root)?;
					let ok = raw["ok"].as_bool().unwrap_or(false);
					let val = if use_compact {
						compact_snapshot_response("restore", raw)
					} else {
						raw
					};
					Ok((val, !ok))
				}
				other => anyhow::bail!("Invalid polaris_snapshot action '{other}'. Expected: create, restore, list"),
			}
		}
		"polaris_bind" => {
			invalidate_target_cache();
			let target_proj = project.or_else(|| default_project.clone());
			let raw = bind::run_bind(
				target_proj,
				opt_u64(args, "placeId"),
				opt_u64(args, "gameId"),
				opt_bool(args, "fromStudio").unwrap_or(false),
				opt_bool(args, "replace").unwrap_or(false),
				session,
				host,
				port,
			)?;
			let ok = raw["ok"].as_bool().unwrap_or(false);
			let val = if opt_bool(args, "compact").unwrap_or(true) {
				compact_simple_ok_response("bind", raw)
			} else {
				raw
			};
			Ok((val, !ok))
		}
		"polaris_bootstrap" => {
			invalidate_target_cache();
			let raw_dir = opt_str(args, "dir").ok_or_else(|| anyhow::anyhow!("Missing required argument 'dir'"))?;
			let target = resolve_target_or_autostart(None, session, host, port, auto_start, default_project)?;
			let dir = resolve_mcp_path_in_context(Path::new(&raw_dir), None, true);
			let raw = bootstrap::run_bootstrap(
				&target,
				&dir,
				opt_str(args, "name").as_deref(),
				opt_bool(args, "force").unwrap_or(false),
				opt_bool(args, "pullScripts").unwrap_or(true),
				opt_timeout_ms(args, 90),
			)?;
			let ok = raw["ok"].as_bool().unwrap_or(false);
			let val = if opt_bool(args, "compact").unwrap_or(true) {
				compact_simple_ok_response("bootstrap", raw)
			} else {
				raw
			};
			Ok((val, !ok))
		}
		"polaris_import_rbxmx" => {
			let raw_source = opt_str(args, "source")
				.or_else(|| opt_str(args, "path"))
				.ok_or_else(|| anyhow::anyhow!("Missing required argument 'source'"))?;
			let parent =
				opt_str(args, "parent").ok_or_else(|| anyhow::anyhow!("Missing required argument 'parent'"))?;
			let proj_hint = project.clone();
			let target = resolve_target_or_autostart(project, session, host, port, auto_start, default_project)?;
			let source = resolve_mcp_path_in_context(Path::new(&raw_source), proj_hint.as_deref(), false);
			let raw = import_rbxmx::run_import_rbxmx(
				&target,
				&source,
				&parent,
				opt_bool(args, "replace").unwrap_or(true),
				opt_bool(args, "recursive").unwrap_or(false),
				opt_bool(args, "createParent").unwrap_or(true),
				opt_str(args, "name"),
				opt_timeout_ms(args, 30),
			)?;
			let ok = raw["ok"].as_bool().unwrap_or(false);
			let val = if opt_bool(args, "compact").unwrap_or(true) {
				compact_import_rbxmx_response(raw)
			} else {
				raw
			};
			Ok((val, !ok))
		}
		"polaris_switch_project" => {
			invalidate_target_cache();
			let raw_project =
				opt_str(args, "project").ok_or_else(|| anyhow::anyhow!("Missing required argument 'project'"))?;
			let raw = switch_project(
				resolve_mcp_path(Path::new(&raw_project)),
				host,
				port,
				opt_bool(args, "scriptsOnly"),
				opt_bool(args, "multiplex").unwrap_or(false),
				opt_bool(args, "stopPrevious").unwrap_or(false),
				opt_bool(args, "restart").unwrap_or(false),
				opt_bool(args, "switchPlugin").unwrap_or(true),
				opt_str(args, "placeName"),
				opt_u16(args, "fromPort"),
				opt_bool(args, "force").unwrap_or(false),
				opt_timeout_ms(args, 8),
				default_project,
			)?;
			let ok = raw["ok"].as_bool().unwrap_or(false);
			let val = if opt_bool(args, "compact").unwrap_or(true) {
				compact_simple_ok_response("switch-project", raw)
			} else {
				raw
			};
			Ok((val, !ok))
		}
		"polaris_set_port" => {
			invalidate_target_cache();
			let target_port = port.ok_or_else(|| anyhow::anyhow!("Missing required argument 'port'"))?;
			let target_host = host.unwrap_or_else(|| String::from("localhost"));
			let place_ids = opt_u64(args, "placeId").into_iter().collect();
			let game_id = opt_u64(args, "gameId");
			let place_name = opt_str(args, "placeName");
			let from_port = opt_u16(args, "fromPort");
			let force = opt_bool(args, "force").unwrap_or(false);
			let wait_ms = args
				.get("timeout")
				.and_then(Value::as_u64)
				.unwrap_or(5)
				.saturating_mul(1000)
				.min(30_000);
			let report = plugin_target::redirect_studio_plugin_scoped(
				&target_host,
				target_port,
				place_ids,
				game_id,
				place_name,
				from_port,
				force,
				wait_ms,
			)?;
			let ok = report.ok;
			let raw = serde_json::to_value(report)?;
			let val = if opt_bool(args, "compact").unwrap_or(true) {
				compact_simple_ok_response("set-port", raw)
			} else {
				raw
			};
			Ok((val, !ok))
		}
		unknown => anyhow::bail!("Unknown Polaris MCP tool: {unknown}"),
	}
}

#[allow(clippy::too_many_arguments)]
fn switch_project(
	raw_project: PathBuf,
	host_override: Option<String>,
	port_override: Option<u16>,
	scripts_only_override: Option<bool>,
	multiplex: bool,
	stop_previous: bool,
	restart: bool,
	switch_plugin: bool,
	place_name: Option<String>,
	from_port: Option<u16>,
	force: bool,
	timeout_ms: u64,
	active_project: &mut Option<PathBuf>,
) -> Result<Value> {
	let resolved = project::resolve(raw_project)?;
	if !resolved.exists() {
		anyhow::bail!("Project file not found: {}", resolved.display());
	}

	let proj = Project::load(&resolved)?;
	if !proj.is_place() {
		anyhow::bail!("Cannot serve non-place project: {}", resolved.display());
	}

	Config::load_workspace(resolved.get_parent());
	let config = Config::new();
	let host = host_override.unwrap_or_else(|| proj.host.clone().unwrap_or_else(|| config.host.clone()));
	let mut port = port_override.unwrap_or_else(|| proj.port.unwrap_or(config.port));
	let scripts_only = scripts_only_override.unwrap_or(config.scripts_only);

	// In multi-Studio mode, if another DIFFERENT project already holds `port`
	// and has a live Studio client connected (and neither multiplex nor force
	// was asked), pick the next free port automatically instead of killing the
	// other Studio instance's server.
	if !multiplex && !force && !restart {
		if let Some((_, holder)) = sessions::find_by_port(port)? {
			if !holder.serves_project(&resolved) {
				let holder_busy = holder.get_address().is_some_and(|addr| {
					client_util::fetch_daemon_status(&client_util::TargetSession {
						address: addr,
						project_header: None,
						session_id: None,
						pid: Some(holder.pid),
					})
					.is_some_and(|st| !st.clients.is_empty())
				});
				if holder_busy || !stop_previous {
					port = server::get_free_port(&host, port.saturating_add(1));
				}
			}
		}
	}

	let address = server::format_address(&host, port);

	let target = client_util::TargetSession {
		address: address.clone(),
		project_header: Some(resolved.to_string_lossy().to_string()),
		session_id: None,
		pid: None,
	};

	// Option A: multiplex onto an already-running daemon on the target port (e.g. shared :8000)
	if multiplex && !server::is_port_free(&host, port) {
		let client = client_util::shared_client();
		let reg_resp = client_util::with_headers_timeout(
			client.post(format!("{address}/routes/register")).json(&json!({
				"project": resolved,
				"scriptsOnly": scripts_only_override,
			})),
			&target,
			3000,
		)
		.send();

		if let Ok(resp) = reg_resp {
			if resp.status().is_success() {
				*active_project = Some(resolved.clone());
				let route: Value = resp.json().unwrap_or_else(|_| json!({}));
				let plugin_switch = if switch_plugin {
					plugin_target::redirect_studio_plugin_scoped(
						&host,
						port,
						proj.place_ids.clone(),
						proj.game_id,
						place_name.clone(),
						from_port,
						force,
						3500,
					)
					.ok()
				} else {
					None
				};
				let status = client_util::fetch_daemon_status(&target);
				return Ok(json!({
					"ok": true,
					"action": "mounted",
					"project": resolved.to_string_lossy(),
					"projectName": proj.name,
					"host": host,
					"port": port,
					"address": address,
					"route": route,
					"studioConnected": status.as_ref().is_some_and(|s| !s.clients.is_empty()),
					"pluginSwitch": plugin_switch,
					"scriptsOnly": scripts_only,
				}));
			}
		}
	}

	// Check if already serving this exact project on the target port
	if !restart {
		if let Some((sid, existing)) = sessions::find_for_project(&resolved)? {
			if existing.port == Some(port) {
				if let Some(mut status) = client_util::fetch_daemon_status(&target) {
					*active_project = Some(resolved.clone());
					let plugin_switch = if switch_plugin && status.clients.is_empty() {
						let sw = plugin_target::redirect_studio_plugin_scoped(
							&host,
							port,
							proj.place_ids.clone(),
							proj.game_id,
							place_name.clone(),
							from_port,
							force,
							3500,
						)
						.ok();
						if let Some(refreshed) = client_util::fetch_daemon_status(&target) {
							status = refreshed;
						}
						sw
					} else {
						None
					};
					return Ok(json!({
						"ok": true,
						"action": "already_running",
						"sessionId": sid,
						"pid": existing.pid,
						"project": resolved.to_string_lossy(),
						"projectName": proj.name,
						"host": host,
						"port": port,
						"address": address,
						"studioConnected": !status.clients.is_empty(),
						"pluginSwitch": plugin_switch,
						"placeId": status.place_id,
						"scriptsOnly": status.scripts_only,
					}));
				}
			}
		}
	}

	let mut stopped_previous = false;

	// Stop any serve daemon currently occupying the exact target port (never touches MCP)
	if let Some((_, holder)) = sessions::find_by_port(port)? {
		if stop::stop_session_safe(&holder) {
			let _ = sessions::remove(&holder);
			stopped_previous = true;
		}
	}

	// Only stop a previous project on a DIFFERENT port if explicitly requested
	// AND it doesn't have an active Studio window attached (unless `force`).
	let prev_session_to_stop = if stop_previous {
		if let Some(ref prev_path) = *active_project {
			if prev_path != &resolved {
				sessions::find_for_project(prev_path)?
					.map(|(_, s)| s)
					.filter(|s| s.port != Some(port))
			} else {
				None
			}
		} else {
			None
		}
	} else {
		None
	};

	// Wait briefly for the port to release after stopping a same-port holder
	if stopped_previous {
		let wait_deadline = Instant::now() + Duration::from_secs(3);
		while Instant::now() < wait_deadline && !server::is_port_free(&host, port) {
			thread::sleep(Duration::from_millis(100));
		}
	}

	serve::spawn_detached_serve(&resolved, Some(&host), Some(port), scripts_only, false, true)?;

	// Poll /status until the newly spawned serve daemon is accepting requests
	let deadline = Instant::now() + Duration::from_millis(timeout_ms.clamp(1500, 30_000));
	let mut ready_status = None;
	while Instant::now() < deadline {
		if let Some(status) = client_util::fetch_daemon_status(&target) {
			ready_status = Some(status);
			break;
		}
		thread::sleep(Duration::from_millis(150));
	}

	let Some(mut status) = ready_status else {
		return Ok(json!({
			"ok": false,
			"errorCode": "SERVE_START_TIMEOUT",
			"project": resolved.to_string_lossy(),
			"host": host,
			"port": port,
			"address": address,
			"error": format!("Timed out waiting for polaris serve to start on {address}"),
		}));
	};

	// Push remote port switch to matching Studio BEFORE optionally stopping previous daemon
	let plugin_switch = if switch_plugin {
		let sw = plugin_target::redirect_studio_plugin_scoped(
			&host,
			port,
			proj.place_ids.clone(),
			proj.game_id,
			place_name,
			from_port,
			force,
			4000,
		)
		.ok();
		if let Some(refreshed) = client_util::fetch_daemon_status(&target) {
			status = refreshed;
		}
		sw
	} else {
		None
	};

	if let Some(prev_session) = prev_session_to_stop {
		let prev_still_connected = !force
			&& prev_session.get_address().is_some_and(|addr| {
				client_util::fetch_daemon_status(&client_util::TargetSession {
					address: addr,
					project_header: None,
					session_id: None,
					pid: Some(prev_session.pid),
				})
				.is_some_and(|st| !st.clients.is_empty())
			});
		if !prev_still_connected && stop::stop_session_safe(&prev_session) {
			let _ = sessions::remove(&prev_session);
			stopped_previous = true;
		}
	}

	*active_project = Some(resolved.clone());
	let session_info = sessions::find_for_project(&resolved)?.or_else(|| sessions::find_by_port(port).ok().flatten());

	Ok(json!({
		"ok": true,
		"action": if stopped_previous { "switched" } else { "started" },
		"sessionId": session_info.as_ref().map(|(id, _)| id.clone()),
		"pid": session_info.as_ref().map(|(_, s)| s.pid),
		"project": resolved.to_string_lossy(),
		"projectName": proj.name,
		"host": host,
		"port": port,
		"address": address,
		"studioConnected": !status.clients.is_empty(),
		"pluginSwitch": plugin_switch,
		"placeId": status.place_id,
		"scriptsOnly": status.scripts_only,
	}))
}

pub fn tool_definitions() -> Value {
	static TOOLS: OnceLock<Value> = OnceLock::new();
	TOOLS
		.get_or_init(|| serde_json::from_str(include_str!("mcp_tools.json")).expect("valid mcp_tools.json"))
		.clone()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn mcp_initialize_and_tools_list_return_valid_jsonrpc() {
		let mut default_project = None;
		let init = handle_rpc_request(json!(1), "initialize", &json!({}), &mut default_project);
		assert!(init.error.is_none());
		let init_res = init.result.unwrap();
		assert_eq!(init_res["serverInfo"]["name"], "polaris");
		assert!(init_res["instructions"].as_str().is_some());

		let tools = handle_rpc_request(json!(2), "tools/list", &json!({}), &mut default_project);
		assert!(tools.error.is_none());
		let arr = tools.result.unwrap()["tools"].as_array().unwrap().clone();
		assert!(arr.len() >= 20);
		for expected in [
			"polaris_switch_project",
			"polaris_sync_files",
			"polaris_tree",
			"polaris_inspect",
			"polaris_logs",
			"polaris_search",
			"polaris_set_props",
			"polaris_project_map",
			"polaris_diagnose",
			"polaris_batch",
			"polaris_ship",
			"polaris_snapshot",
			"polaris_bind",
			"polaris_bootstrap",
			"polaris_import_rbxmx",
			"polaris_install_mesh",
			"polaris_raycast_audit",
			"polaris_aabb_overlap",
			"polaris_apply_lighting",
			"polaris_terrain_river",
			"polaris_terrain_path",
		] {
			assert!(arr.iter().any(|t| t["name"] == expected), "missing tool {expected}");
		}
		let install_mesh = arr.iter().find(|t| t["name"] == "polaris_install_mesh").unwrap();
		for prop in [
			"snapToGround",
			"embedDepth",
			"maxSlopeDeg",
			"alignToNormal",
			"yieldEvery",
		] {
			assert!(
				install_mesh["inputSchema"]["properties"].get(prop).is_some(),
				"missing polaris_install_mesh property {prop}"
			);
		}
	}

	#[test]
	fn compact_formatters_reduce_token_payload() {
		let tree_raw = json!({
			"ok": true,
			"path": "Workspace",
			"nodeCount": 2,
			"truncated": false,
			"tree": {
				"name": "Workspace",
				"class": "Workspace",
				"childCount": 1,
				"children": [{ "name": "Baseplate", "class": "Part", "childCount": 0 }]
			}
		});
		let tree_c = compact_tree_response(tree_raw);
		assert_eq!(
			tree_c.as_str().unwrap(),
			"# Workspace (2 nodes)\nWorkspace [Workspace] (1)\n  Baseplate [Part]"
		);

		let logs_raw = json!({
			"ok": true,
			"source": "lastPlaytest",
			"totalMatched": 2,
			"truncated": false,
			"logs": [
				{ "ts": 1, "role": "server", "level": "error", "count": 12, "msg": "Nil index" },
				{ "ts": 2, "role": "client", "level": "warn", "msg": "Yield" }
			]
		});
		let logs_c = compact_logs_response(logs_raw);
		assert_eq!(
			logs_c.as_str().unwrap(),
			"# logs (2 matched source=lastPlaytest)\n[server:error x12] Nil index\n[client:warn] Yield"
		);

		let search_raw = json!({
			"ok": true,
			"count": 1,
			"truncated": false,
			"matches": [{
				"path": "ServerScriptService.Main",
				"class": "Script",
				"hits": [{ "line": 4, "text": "print('hi')" }]
			}]
		});
		let search_c = compact_search_response(search_raw);
		assert_eq!(
			search_c.as_str().unwrap(),
			"# search (1 matches)\nServerScriptService.Main [Script] | L4: print('hi')"
		);

		let push_raw = json!({
			"ok": true,
			"mode": "edit",
			"dryRun": false,
			"scriptsOnly": false,
			"additions": 0,
			"updates": 1,
			"removals": 0,
			"checkedScripts": 1,
			"mismatched": [],
			"recentErrors": []
		});
		let push_c = compact_push_response(push_raw);
		assert_eq!(push_c.as_str().unwrap(), "OK push | +0 ~1 -0 | verified=1");

		let inspect_err = json!({
			"ok": false,
			"error": "Instance not found: StarterGui.HUD.TopBarr",
			"lastValidPath": "StarterGui.HUD",
			"closestChildren": ["TopBar [Frame]", "BottomBar [Frame]"]
		});
		let inspect_c = compact_inspect_response(inspect_err);
		assert!(inspect_c
			.as_str()
			.unwrap()
			.contains("lastValid: StarterGui.HUD | closest: TopBar [Frame]"));

		let sync_ok = json!({
			"ok": true,
			"acknowledged": true,
			"synced": 3,
			"failed": 0,
			"results": [
				{ "file": "a.luau", "ok": true },
				{ "file": "b.luau", "ok": true },
				{ "file": "c.luau", "ok": true }
			]
		});
		assert_eq!(
			compact_sync_files_response(sync_ok).as_str().unwrap(),
			"OK synced=3 ack=true"
		);

		let batch_set = json!({
			"ok": true,
			"count": 2,
			"failed": 0,
			"results": [
				{ "index": 1, "op": "create", "ok": true, "path": "StarterGui.HUD.Card", "createdCount": 4 },
				{ "index": 2, "op": "set", "ok": true, "path": "StarterGui.HUD" }
			]
		});
		assert_eq!(
			compact_set_props_response(batch_set).as_str().unwrap(),
			"OK ops=2\n  + StarterGui.HUD.Card (4 insts)"
		);
	}

	#[test]
	fn cap_diff_and_exec_truncate_large_payloads() {
		let diff = json!({
			"ok": true,
			"additions": [1, 2, 3, 4],
			"updates": [1, 2],
			"removals": []
		});
		let capped = cap_diff_response(diff.clone(), false, 2);
		assert_eq!(capped["totals"]["additions"], 4);
		assert_eq!(capped["additions"].as_array().unwrap().len(), 2);
		assert_eq!(capped["truncated"], true);

		let summary = cap_diff_response(diff, true, 10);
		assert!(summary.get("additions").is_none());
		assert_eq!(summary["totals"]["updates"], 2);

		let big = "a".repeat(2000);
		let exec_val = json!({
			"ok": true,
			"requestId": "req-1",
			"result": big,
			"logs": [{"level": "print", "message": "1"}, {"level": "print", "message": "2"}, {"level": "print", "message": "3"}]
		});
		let capped_exec = cap_exec_response(exec_val, 2, 300);
		assert!(capped_exec.get("requestId").is_none());
		assert_eq!(capped_exec["logs"].as_array().unwrap().len(), 2);
		assert_eq!(capped_exec["logsTruncated"], 1);
		assert_eq!(capped_exec["resultTruncated"], true);
	}

	#[test]
	fn detects_workspace_games_dir_and_formats_resolve_assets() {
		let unique = format!(
			"polaris_ws_test_{}_{}",
			std::process::id(),
			std::time::SystemTime::now()
				.duration_since(std::time::UNIX_EPOCH)
				.unwrap_or_default()
				.as_nanos()
		);
		let root = std::env::temp_dir().join(unique);
		let games_dir = root.join("games");
		let game_dir = games_dir.join("TestGame");
		std::fs::create_dir_all(&game_dir).unwrap();
		std::fs::write(
			game_dir.join("default.project.json"),
			r#"{ "name": "TestGame", "tree": { "$className": "DataModel" } }"#,
		)
		.unwrap();

		let detected_from_root = detect_workspace_games_dir(Some(&root));
		assert_eq!(detected_from_root.as_deref(), Some(games_dir.as_path()));

		let detected_from_games = detect_workspace_games_dir(Some(&games_dir));
		assert_eq!(detected_from_games.as_deref(), Some(games_dir.as_path()));

		let _ = std::fs::remove_dir_all(&root);

		let res_val = json!({
			"ok": true,
			"clean": false,
			"hasMismatches": true,
			"scannedInstances": 333,
			"scannedReferences": 12,
			"uniqueAssetCount": 4,
			"decalCount": 1,
			"mismatchCount": 0,
			"fixedCount": 0,
			"issues": [{
				"kind": "decal_instead_of_image",
				"path": "Workspace.ChairTemplate.SurfaceAppearance",
				"property": "ColorMap",
				"assetUrl": "rbxassetid://11111",
				"resolvedImageUrl": "rbxassetid://22222"
			}]
		});
		let txt = compact_resolve_assets_response(res_val);
		let s = txt.as_str().unwrap();
		assert!(s.contains("OK resolve-assets mismatches_found"));
		assert!(
			s.contains("Workspace.ChairTemplate.SurfaceAppearance.ColorMap: rbxassetid://11111 -> rbxassetid://22222")
		);

		let err_val = json!({
			"ok": false,
			"errorCode": "RESOLVE_ASSETS_TIMEOUT",
			"error": "Timed out waiting for Studio"
		});
		let err_txt = compact_resolve_assets_response(err_val);
		assert!(err_txt.as_str().unwrap().contains("ERR"));
	}

	#[test]
	fn timeout_and_workspace_active_project_formatting() {
		assert_eq!(opt_timeout_ms(&json!({}), 15), 15_000);
		assert_eq!(opt_timeout_ms(&json!({ "timeout": 90 }), 15), 90_000);
		assert_eq!(opt_timeout_ms(&json!({ "timeout": 999 }), 15), 300_000);
		assert_eq!(opt_timeout_ms(&json!({ "timeoutMs": 65000 }), 15), 65_000);

		let sessions = vec![
			json!({
				"id": "workspace",
				"address": "http://localhost:8000",
				"project": "games/DeepCast/default.project.json",
				"activeProject": "DeepCast",
				"multiProject": true,
				"routeCount": 4,
				"healthy": true,
				"studioConnected": true,
				"studioMode": "edit",
				"placeId": 77185698423615u64
			}),
			json!({
				"id": "idle-ws",
				"address": "http://localhost:8001",
				"multiProject": true,
				"routeCount": 4,
				"healthy": true,
				"studioConnected": false
			}),
		];
		let out = compact_list_response(&sessions);
		let s = out.as_str().unwrap();
		assert!(
			s.contains("workspace | http://localhost:8000 | DeepCast | connected(edit) place=77185698423615"),
			"{s}"
		);
		assert!(
			s.contains("idle-ws | http://localhost:8001 | workspace(4) | waiting"),
			"{s}"
		);

		// Verify visual drift & compact diff formatting for DisplayOrder, Lighting, and SurfaceAppearance
		let prev_v = json!({
			"lighting": { "ClockTime": 14.0, "Brightness": 2.0, "Technology": "Enum.Technology.Future" },
			"lightingChildren": [],
			"screenGuis": [
				{ "path": "StarterGui.HUD", "name": "HUD", "displayOrder": 5, "enabled": true }
			],
			"displayOrderCollisions": [],
			"surfaceAppearances": [
				{ "path": "Workspace.Rod.SurfaceAppearance", "colorMap": "rbxassetid://111" }
			],
			"surfaceAppearanceCount": 1,
			"emptyColorMaps": []
		});
		let curr_v = json!({
			"lighting": { "ClockTime": 20.5, "Brightness": 2.0, "Technology": "Enum.Technology.Future" },
			"lightingChildren": [],
			"screenGuis": [
				{ "path": "StarterGui.HUD", "name": "HUD", "displayOrder": 10, "enabled": true },
				{ "path": "StarterGui.Shop", "name": "Shop", "displayOrder": 10, "enabled": true }
			],
			"displayOrderCollisions": [{ "displayOrder": 10, "screenGuis": ["HUD", "Shop"] }],
			"surfaceAppearances": [
				{ "path": "Workspace.Rod.SurfaceAppearance", "colorMap": "rbxassetid://222" }
			],
			"surfaceAppearanceCount": 1,
			"emptyColorMaps": []
		});
		let (drift, summary) = crate::server::sync_ops::compute_visual_drift_and_summary(Some(&prev_v), &curr_v);
		assert!(drift
			.iter()
			.any(|d| d["category"] == "lighting" && d["property"] == "ClockTime"));
		assert!(drift
			.iter()
			.any(|d| d["category"] == "ui" && d["property"] == "displayOrder"));
		assert!(drift
			.iter()
			.any(|d| d["category"] == "surfaceAppearance" && d["property"] == "colorMap"));

		let compact_diff = compact_diff_text(
			json!({
				"ok": true,
				"additions": [],
				"updates": [],
				"removals": [],
				"visualDrift": drift,
				"visualSummary": summary,
			}),
			false,
			20,
		);
		let diff_str = compact_diff.as_str().unwrap();
		assert!(diff_str.contains("# visualDrift"), "{diff_str}");
		assert!(diff_str.contains("DisplayOrder=10 collision: HUD, Shop"), "{diff_str}");
		assert!(diff_str.contains("[lighting] Lighting.ClockTime"), "{diff_str}");
		assert!(
			diff_str.contains("[surfaceAppearance] Workspace.Rod.SurfaceAppearance.colorMap"),
			"{diff_str}"
		);
	}

	#[test]
	fn resolve_mcp_path_in_context_handles_relative_project_and_output_paths() {
		let tmp = std::env::temp_dir().join(format!("polaris_mcp_relpath_{}", std::process::id()));
		let _ = std::fs::remove_dir_all(&tmp);
		let game_dir = tmp.join("games").join("DeepCast");
		let script_path = game_dir.join("src").join("Init.server.luau");
		std::fs::create_dir_all(script_path.parent().unwrap()).unwrap();
		std::fs::write(&script_path, "print('hi')").unwrap();

		// Relative script path resolves against explicit project hint
		let resolved_script = resolve_mcp_path_in_context(Path::new("src/Init.server.luau"), Some(&game_dir), false);
		assert_eq!(resolved_script, script_path);

		// Non-existent output target anchors under project/workspace hint when anchor_if_missing=true
		let new_out = resolve_mcp_path_in_context(Path::new("exports/Model.rbxmx"), Some(&game_dir), true);
		assert_eq!(new_out, game_dir.join("exports/Model.rbxmx"));

		let _ = std::fs::remove_dir_all(&tmp);
	}

	#[test]
	fn polaris_logs_truncates_oversized_recursive_lines_to_1000_chars() {
		let giant_recursive = format!(
			"table: 0xdeadbeef {{ AssemblyRootPart = {} }}",
			"AssemblyRootPart -> ".repeat(3000)
		);
		assert!(giant_recursive.chars().count() > 50_000);

		let capped = crate::core::truncate_log_line(&giant_recursive, crate::core::MAX_LOG_LINE_CHARS);
		assert!(capped.chars().count() <= 1000);
		assert!(capped.ends_with("... <truncated>"));

		let mut raw = json!({
			"ok": true,
			"totalMatched": 1,
			"truncated": false,
			"logs": [{
				"ts": 100,
				"level": "output",
				"msg": giant_recursive
			}]
		});
		sanitize_logs_payload(&mut raw);
		let raw_msg = raw["logs"][0]["msg"].as_str().unwrap();
		assert!(raw_msg.chars().count() <= 1000);
		assert!(raw_msg.ends_with("... <truncated>"));

		let compact = compact_logs_response(raw);
		let text = compact.as_str().unwrap();
		for line in text.lines() {
			assert!(
				line.chars().count() <= 1000,
				"compact log line exceeded 1000 chars: {}",
				line.chars().count()
			);
		}
	}

	#[test]
	fn mcp_char_budget_and_tree_folding_prevent_token_bloat() {
		// 1. Global byte budget truncates cleanly on line boundary with hint
		let huge = (0..500)
			.map(|i| format!("  Part_{i} [Part] @(10.0,20.0,30.0) [4.0,4.0,4.0]"))
			.collect::<Vec<_>>()
			.join("\n");
		assert!(huge.len() > 20_000);
		let capped = enforce_mcp_char_budget(huge, 2000, "polaris_tree");
		assert!(capped.len() <= 2000, "len={}", capped.len());
		assert!(capped.contains("truncated"));
		assert!(capped.contains("polaris_tree"));

		// 2. Tree folds identical sibling leaves + renders omittedSummary + caps prompts/spawns
		let mut children = Vec::new();
		for _ in 0..40 {
			children.push(json!({ "name": "Tree", "class": "Model", "childCount": 0 }));
		}
		children.push(json!({ "name": "Spawn", "class": "SpawnLocation", "childCount": 0 }));
		let mut prompts = Vec::new();
		for i in 0..30 {
			prompts.push(json!({ "path": format!("Workspace.P{i}"), "actionText": "Interact" }));
		}
		let tree_raw = json!({
			"ok": true,
			"path": "Workspace.Map",
			"nodeCount": 42,
			"truncated": false,
			"tree": {
				"name": "Map",
				"class": "Folder",
				"childCount": 90,
				"children": children,
				"omittedChildren": 49,
				"omittedSummary": { "Part": 35, "MeshPart": 14 }
			},
			"proximityPromptsTotal": 30,
			"proximityPrompts": prompts
		});
		let out = compact_tree_response(tree_raw);
		let text = out.as_str().unwrap();
		assert!(text.contains("Tree [Model] x40"), "{text}");
		assert!(text.contains("... +49 more (35 Part, 14 MeshPart)"), "{text}");
		assert!(text.contains("# ProximityPrompts (30)"), "{text}");
		assert!(text.contains("... +15 more prompts"), "{text}");
		assert!(text.len() < 1500, "expected folded tree < 1500B, got {}", text.len());

		// 3. install_mesh 200 instances -> tiny compact summary
		let instances: Vec<Value> = (0..200)
			.map(|i| {
				json!({
					"name": format!("Pine_{i}"),
					"path": format!("Workspace.Map.Trees.Pine_{i}"),
					"position": { "x": i as f64, "y": 4.0, "z": 10.0 },
					"size": { "x": 6.0, "y": 14.0, "z": 6.0 },
					"snapped": true,
					"groundMaterial": "Grass"
				})
			})
			.collect();
		let mesh_raw = json!({
			"ok": true,
			"meshId": "rbxassetid://999",
			"parent": "Workspace.Map.Trees",
			"installedCount": 200,
			"skippedCount": 0,
			"snapToGround": true,
			"instances": instances
		});
		let mesh_compact = compact_install_mesh_response(mesh_raw);
		let ms = mesh_compact.as_str().unwrap();
		assert!(ms.contains("OK install-mesh installed=200 skipped=0"), "{ms}");
		assert!(ms.contains("... +195 more instances"), "{ms}");
		assert!(ms.len() < 600, "expected < 600B, got {}", ms.len());

		// 4. ship PASS stays tiny & readable
		let ship_pass = json!({
			"ok": true,
			"verdict": "PASS",
			"stage": "done",
			"totalDurationMs": 4200,
			"check": { "ok": true, "issueCount": 0, "trapCount": 0 },
			"push": { "ok": true, "additions": 0, "updates": 2, "removals": 0 },
			"smoke": {
				"ok": true,
				"durationSec": 3.0,
				"bootTimeMs": 1200,
				"serverConnected": true,
				"clientConnected": true,
				"playerSpawned": true,
				"fellToVoid": false,
				"serverErrors": [],
				"clientErrors": [],
				"assetErrors": [],
				"warnings": []
			}
		});
		let ship_s = compact_ship_response(ship_pass);
		assert!(
			ship_s.as_str().unwrap().starts_with(
				"PASS ship stage=done (4200ms) | check:err=0,traps=0 | push:+0~2-0 | smoke:ok=true,spawn=true"
			),
			"{}",
			ship_s
		);

		// 5. diagnose omits healthy remotes list when scope='all' and orphanCount=0
		let diag = json!({
			"ok": true,
			"scope": "all",
			"placeName": "Demo",
			"placeId": 123,
			"remotes": {
				"total": 12,
				"orphanCount": 0,
				"items": [
					{ "path": "ReplicatedStorage.Remotes.A", "class": "RemoteEvent", "serverRefs": 1, "clientRefs": 1 }
				]
			}
		});
		let diag_s = compact_diagnose_response(diag);
		let ds = diag_s.as_str().unwrap();
		assert!(ds.contains("remotes: total=12 orphans=0"), "{ds}");
		assert!(
			!ds.contains("ReplicatedStorage.Remotes.A"),
			"should hide healthy remotes in scope=all: {ds}"
		);
	}
}
