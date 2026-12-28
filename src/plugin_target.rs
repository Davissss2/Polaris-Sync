//! Remote plugin target directives & multi-Studio-safe port-switching orchestration.
//!
//! Enables AI agents, MCP tools and CLI commands to steer one or more Roblox
//! Studio instances to their matching Polaris server ports safely:
//! 1. Direct push (`POST /switch-server` -> `Message::SwitchServer` over `/read`)
//!    for connected Studio plugins (respects `placeIds`, `gameId`, `placeName`,
//!    `fromPort`, and never hijacks a connected Studio on another project unless
//!    explicitly matched or `force = true`).
//! 2. Multi-target directive store (`~/.polaris/plugin-target.json`) so several
//!    Studio windows can be steered concurrently without overwriting each other,
//!    resolved per-window on `GET /details?placeId=&gameId=&placeName=`.
//! 3. Transient redirect beacon on port `8000` (when free and no active session
//!    delivered the switch) so idle plugins polling `:8000` can be steered even
//!    to ports outside `8000..8010`.

use anyhow::{bail, Result};
use reqwest::header::AUTHORIZATION;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
	fs,
	io::{Read, Write},
	net::{TcpListener, TcpStream},
	path::PathBuf,
	sync::{
		atomic::{AtomicBool, Ordering},
		Arc,
	},
	thread,
	time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crate::{client_util, server, sessions, util};

/// Directives remain advertised on `GET /details` for 2 minutes so freshly
/// opened or polling Studio plugins pick them up without reviving stale
/// directives from previous days.
const PLUGIN_TARGET_TTL_MS: u64 = 120_000;

/// Maximum concurrent active directives kept in `plugin-target.json`.
const MAX_ACTIVE_TARGETS: usize = 16;

/// Default port that a fresh or idle Roblox Studio plugin polls.
const DEFAULT_PLUGIN_PORT: u16 = 8000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PluginTarget {
	pub host: String,
	pub port: u16,
	pub nonce: u64,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub place_ids: Vec<u64>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub game_id: Option<u64>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub place_name: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub from_port: Option<u16>,
	#[serde(default)]
	pub force: bool,
}

impl PluginTarget {
	pub fn is_scoped(&self) -> bool {
		!self.place_ids.is_empty()
			|| self.game_id.is_some_and(|g| g != 0)
			|| self.place_name.as_ref().is_some_and(|n| !n.trim().is_empty())
			|| self.from_port.is_some()
	}

	fn scope_key(&self) -> (Vec<u64>, Option<u64>, Option<String>, Option<u16>) {
		let mut pids = self.place_ids.clone();
		pids.sort_unstable();
		let pname = self.place_name.as_ref().map(|s| normalize_place_name(s));
		(pids, self.game_id, pname, self.from_port)
	}

	fn specificity(&self) -> u8 {
		let mut score = 0u8;
		if !self.place_ids.is_empty() {
			score += 4;
		}
		if self.game_id.is_some_and(|g| g != 0) {
			score += 3;
		}
		if self.place_name.as_ref().is_some_and(|n| !n.trim().is_empty()) {
			score += 2;
		}
		if self.from_port.is_some() {
			score += 1;
		}
		score
	}

	/// Strictly checks whether this directive applies to a Studio window with
	/// the given `(place_id, game_id, place_name)`.
	pub fn matches_studio(&self, place_id: Option<u64>, game_id: Option<u64>, place_name: Option<&str>) -> bool {
		if !self.place_ids.is_empty() {
			match place_id {
				Some(pid) if pid != 0 && self.place_ids.contains(&pid) => {}
				_ => return false,
			}
		}

		if let Some(expected_game) = self.game_id.filter(|&g| g != 0) {
			match game_id {
				Some(gid) if gid == expected_game => {}
				_ => return false,
			}
		}

		if let Some(ref expected_name) = self.place_name {
			let expected_norm = normalize_place_name(expected_name);
			if !expected_norm.is_empty() {
				let Some(actual_raw) = place_name else {
					return false;
				};
				let actual_norm = normalize_place_name(actual_raw);
				if actual_norm.is_empty()
					|| (actual_norm != expected_norm
						&& !actual_norm.contains(&expected_norm)
						&& !expected_norm.contains(&actual_norm))
				{
					return false;
				}
			}
		}

		true
	}
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct PluginTargetStore {
	#[serde(default)]
	last_nonce: u64,
	#[serde(default)]
	targets: Vec<PluginTarget>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SwitchReport {
	pub ok: bool,
	pub host: String,
	pub port: u16,
	pub address: String,
	pub nonce: u64,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub place_ids: Vec<u64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub game_id: Option<u64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub place_name: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub from_port: Option<u16>,
	pub force: bool,
	pub sessions_notified: usize,
	pub clients_notified: usize,
	pub beacon_served: bool,
	pub already_connected: bool,
	pub studio_connected: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BeaconDetails<'a> {
	version: &'static str,
	name: &'static str,
	place_ids: &'a [u64],
	root_refs: &'a [u8],
	redirect_only: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	plugin_target: Option<&'a PluginTarget>,
}

fn now_ms() -> u64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map(|d| d.as_millis() as u64)
		.unwrap_or(0)
}

pub fn normalize_place_name(name: &str) -> String {
	let trimmed = name.trim();
	let stripped = trimmed
		.strip_suffix(".rbxlx")
		.or_else(|| trimmed.strip_suffix(".rbxl"))
		.or_else(|| trimmed.strip_suffix(" - Roblox Studio"))
		.unwrap_or(trimmed);
	stripped.trim().to_lowercase()
}

/// Normalizes bind-all / loopback addresses into a host Studio can connect to.
pub fn normalize_host(host: &str) -> String {
	let trimmed = host.trim();
	match trimmed {
		"" | "0.0.0.0" | "::" | "[::]" | "127.0.0.1" | "::1" | "[::1]" => String::from("localhost"),
		other => other.to_owned(),
	}
}

/// Normalizes a daemon base URL (e.g. `http://127.0.0.1:8000` -> `http://localhost:8000`)
/// so Roblox Studio 0.751+ `HttpService:RequestAsync` never rejects it with
/// `Request to private/reserved IP addresses is not allowed`.
pub fn studio_safe_daemon_url(address: &str) -> String {
	let trimmed = address.trim().trim_end_matches('/');
	let Some((scheme, rest)) = trimmed.split_once("://") else {
		return trimmed.to_owned();
	};
	let (authority, path_suffix) = match rest.find('/') {
		Some(idx) => (&rest[..idx], &rest[idx..]),
		None => (rest, ""),
	};
	let normalized_authority = if let Some(after_bracket) = authority.strip_prefix('[') {
		if let Some((host, tail)) = after_bracket.split_once(']') {
			let safe_host = normalize_host(host);
			if safe_host.contains(':') {
				format!("[{safe_host}]{tail}")
			} else {
				format!("{safe_host}{tail}")
			}
		} else {
			authority.to_owned()
		}
	} else if let Some((host, port)) = authority.rsplit_once(':') {
		format!("{}:{port}", normalize_host(host))
	} else {
		normalize_host(authority)
	};
	format!("{scheme}://{normalized_authority}{path_suffix}")
}

pub fn target_file_path() -> Result<PathBuf> {
	Ok(util::get_data_dir()?.join("plugin-target.json"))
}

fn read_store() -> PluginTargetStore {
	let Ok(path) = target_file_path() else {
		return PluginTargetStore::default();
	};
	let Ok(raw) = fs::read_to_string(path) else {
		return PluginTargetStore::default();
	};

	if let Ok(store) = serde_json::from_str::<PluginTargetStore>(&raw) {
		if !store.targets.is_empty() || store.last_nonce > 0 {
			return store;
		}
	}

	// Backwards compatibility with single-target format
	if let Ok(single) = serde_json::from_str::<PluginTarget>(&raw) {
		return PluginTargetStore {
			last_nonce: single.nonce,
			targets: vec![single],
		};
	}

	PluginTargetStore::default()
}

pub fn read_all_active() -> Vec<PluginTarget> {
	let now = now_ms();
	read_store()
		.targets
		.into_iter()
		.filter(|t| now.saturating_sub(t.nonce) <= PLUGIN_TARGET_TTL_MS)
		.collect()
}

/// Returns the most recent active directive regardless of Studio identity.
pub fn read_active() -> Option<PluginTarget> {
	read_all_active().into_iter().max_by_key(|t| t.nonce)
}

/// Resolves the best matching active directive for a specific Roblox Studio
/// instance identified by `(place_id, game_id, place_name)`.
pub fn read_active_for(place_id: Option<u64>, game_id: Option<u64>, place_name: Option<&str>) -> Option<PluginTarget> {
	let active = read_all_active();
	select_best_target(&active, place_id, game_id, place_name).cloned()
}

/// Pure selection helper (unit-testable without touching `~/.polaris`).
pub fn select_best_target<'a>(
	targets: &'a [PluginTarget],
	place_id: Option<u64>,
	game_id: Option<u64>,
	place_name: Option<&str>,
) -> Option<&'a PluginTarget> {
	targets
		.iter()
		.filter(|t| t.matches_studio(place_id, game_id, place_name))
		.max_by_key(|t| (t.specificity(), t.nonce))
}

/// Persists a new monotonic plugin target directive to `~/.polaris/plugin-target.json`
/// without overwriting active directives targeting other Studio windows/places.
pub fn write_target(host: &str, port: u16, place_ids: Vec<u64>, game_id: Option<u64>) -> Result<PluginTarget> {
	write_target_scoped(host, port, place_ids, game_id, None, None, false)
}

pub fn write_target_scoped(
	host: &str,
	port: u16,
	place_ids: Vec<u64>,
	game_id: Option<u64>,
	place_name: Option<String>,
	from_port: Option<u16>,
	force: bool,
) -> Result<PluginTarget> {
	if port == 0 {
		bail!("Target port must be between 1 and 65535");
	}

	let now = now_ms();
	let mut store = read_store();
	let max_existing = store
		.targets
		.iter()
		.map(|t| t.nonce)
		.max()
		.unwrap_or(0)
		.max(store.last_nonce);
	let nonce = now.max(max_existing.saturating_add(1));

	let cleaned_name = place_name.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());

	let target = PluginTarget {
		host: normalize_host(host),
		port,
		nonce,
		place_ids,
		game_id,
		place_name: cleaned_name,
		from_port,
		force,
	};

	let new_scope = target.scope_key();
	store
		.targets
		.retain(|t| now.saturating_sub(t.nonce) <= PLUGIN_TARGET_TTL_MS && t.scope_key() != new_scope);
	store.targets.push(target.clone());
	if store.targets.len() > MAX_ACTIVE_TARGETS {
		let excess = store.targets.len() - MAX_ACTIVE_TARGETS;
		store.targets.drain(0..excess);
	}
	store.last_nonce = nonce;

	let path = target_file_path()?;
	if let Some(parent) = path.parent() {
		fs::create_dir_all(parent)?;
	}
	fs::write(path, serde_json::to_string_pretty(&store)?)?;

	Ok(target)
}

fn post_switch_to_session(address: &str, target: &PluginTarget) -> Option<usize> {
	let client = client_util::http_client(1500).ok()?;
	let mut req = client.post(format!("{address}/switch-server")).json(&json!({
		"host": target.host,
		"port": target.port,
		"nonce": target.nonce,
		"placeIds": target.place_ids,
		"gameId": target.game_id,
		"placeName": target.place_name,
		"fromPort": target.from_port,
		"force": target.force,
		"writeDirective": false,
	}));
	if let Some(token) = util::read_token() {
		req = req.header(AUTHORIZATION, format!("Bearer {token}"));
	}
	let resp = req.send().ok()?;
	if !resp.status().is_success() {
		return None;
	}
	let body: Value = resp.json().unwrap_or_else(|_| json!({}));
	let clients = body.get("clientsNotified").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
	Some(clients)
}

/// Notifies other running `polaris serve` sessions (respecting `target.from_port`
/// when set) to redirect matching Roblox Studio clients to `target`.
pub fn notify_other_sessions(target: &PluginTarget) -> (usize, usize) {
	let Ok(active) = sessions::purge_dead() else {
		return (0, 0);
	};

	let mut sessions_notified = 0usize;
	let mut clients_notified = 0usize;
	let mut visited_ports = Vec::new();

	for (_, session) in active {
		let Some(session_port) = session.port else {
			continue;
		};
		if session_port == target.port || visited_ports.contains(&session_port) {
			continue;
		}
		if let Some(only_from) = target.from_port {
			if session_port != only_from {
				continue;
			}
		}
		visited_ports.push(session_port);

		if let Some(address) = session.get_address() {
			if let Some(notified) = post_switch_to_session(&address, target) {
				sessions_notified += 1;
				clients_notified += notified;
			}
		}
	}

	(sessions_notified, clients_notified)
}

/// Fire-and-forget notification used by `polaris serve` right after startup so
/// matching (or idle) Studio plugins hop to the newly started server's port
/// without hijacking another Studio instance already bound to a different game.
pub fn notify_other_sessions_async(target: PluginTarget) {
	// Only push live SwitchServer to other running daemons if this server is
	// explicitly scoped to a place/game (so we never disrupt unrelated connected
	// Studio windows when spinning up an unbound project).
	if !target.is_scoped() && !target.force {
		return;
	}

	thread::spawn(move || {
		thread::sleep(Duration::from_millis(180));
		let _ = notify_other_sessions(&target);
	});
}

fn parse_query_param(query: &str, key: &str) -> Option<String> {
	for pair in query.split('&') {
		if let Some((k, v)) = pair.split_once('=') {
			if k == key && !v.is_empty() {
				return Some(v.replace("%20", " ").replace('+', " "));
			}
		}
	}
	None
}

fn handle_beacon_connection(mut stream: TcpStream, target: &PluginTarget, served: &AtomicBool) {
	let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
	let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));

	let mut buf = [0u8; 1024];
	let n = stream.read(&mut buf).unwrap_or(0);
	let req = String::from_utf8_lossy(&buf[..n]);
	let first_line = req.lines().next().unwrap_or("");

	if first_line.starts_with("GET /details") {
		let path_part = first_line.split_whitespace().nth(1).unwrap_or("");
		let query = path_part.split_once('?').map(|(_, q)| q).unwrap_or("");
		let req_place_id = parse_query_param(query, "placeId").and_then(|v| v.parse::<u64>().ok());
		let req_game_id = parse_query_param(query, "gameId").and_then(|v| v.parse::<u64>().ok());
		let req_place_name = parse_query_param(query, "placeName");

		let resolved = read_active_for(req_place_id, req_game_id, req_place_name.as_deref()).or_else(|| {
			target
				.matches_studio(req_place_id, req_game_id, req_place_name.as_deref())
				.then(|| target.clone())
		});

		let details = BeaconDetails {
			version: env!("CARGO_PKG_VERSION"),
			name: "",
			place_ids: &[],
			root_refs: &[],
			redirect_only: true,
			plugin_target: resolved.as_ref(),
		};

		if let Ok(payload) = rmp_serde::to_vec_named(&details) {
			let header = format!(
				"HTTP/1.1 200 OK\r\nContent-Type: application/msgpack\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
				payload.len()
			);
			if stream.write_all(header.as_bytes()).is_ok() && stream.write_all(&payload).is_ok() {
				let _ = stream.flush();
				if resolved.is_some() {
					served.store(true, Ordering::Relaxed);
				}
			}
		}
	} else {
		let body = b"Polaris redirect beacon";
		let header = format!(
			"HTTP/1.1 404 Not Found\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
			body.len()
		);
		let _ = stream.write_all(header.as_bytes());
		let _ = stream.write_all(body);
		let _ = stream.flush();
	}
}

fn spawn_redirect_beacon(
	target: PluginTarget,
	stop: Arc<AtomicBool>,
	served: Arc<AtomicBool>,
) -> Option<thread::JoinHandle<()>> {
	let v4 = TcpListener::bind(("127.0.0.1", DEFAULT_PLUGIN_PORT)).ok()?;
	let _ = v4.set_nonblocking(true);
	let v6 = TcpListener::bind(("::1", DEFAULT_PLUGIN_PORT)).ok();
	if let Some(ref l6) = v6 {
		let _ = l6.set_nonblocking(true);
	}

	Some(thread::spawn(move || {
		while !stop.load(Ordering::Relaxed) {
			let mut accepted = false;
			if let Ok((stream, _)) = v4.accept() {
				accepted = true;
				handle_beacon_connection(stream, &target, &served);
			}
			if let Some(ref l6) = v6 {
				if let Ok((stream, _)) = l6.accept() {
					accepted = true;
					handle_beacon_connection(stream, &target, &served);
				}
			}
			if !accepted {
				thread::sleep(Duration::from_millis(35));
			}
		}
	}))
}

/// Switches a matching Roblox Studio plugin's active host/port remotely across
/// all three delivery tiers (live push, per-window `/details` directive, and
/// transient `:8000` redirect beacon).
pub fn redirect_studio_plugin(
	host: &str,
	port: u16,
	place_ids: Vec<u64>,
	game_id: Option<u64>,
	wait_ms: u64,
) -> Result<SwitchReport> {
	redirect_studio_plugin_scoped(host, port, place_ids, game_id, None, None, false, wait_ms)
}

#[allow(clippy::too_many_arguments)]
pub fn redirect_studio_plugin_scoped(
	host: &str,
	port: u16,
	place_ids: Vec<u64>,
	game_id: Option<u64>,
	place_name: Option<String>,
	from_port: Option<u16>,
	force: bool,
	wait_ms: u64,
) -> Result<SwitchReport> {
	let target = write_target_scoped(host, port, place_ids, game_id, place_name, from_port, force)?;
	let address = server::format_address(&target.host, target.port);
	let target_session = client_util::TargetSession {
		address: address.clone(),
		project_header: None,
		session_id: None,
		pid: None,
	};

	let initial_status = client_util::fetch_daemon_status(&target_session);
	let already_connected = initial_status.as_ref().is_some_and(|s| !s.clients.is_empty());

	let (sessions_notified, clients_notified) = if target.is_scoped() || target.force {
		notify_other_sessions(&target)
	} else {
		(0, 0)
	};

	if already_connected {
		return Ok(SwitchReport {
			ok: true,
			host: target.host,
			port: target.port,
			address,
			nonce: target.nonce,
			place_ids: target.place_ids,
			game_id: target.game_id,
			place_name: target.place_name,
			from_port: target.from_port,
			force: target.force,
			sessions_notified,
			clients_notified,
			beacon_served: false,
			already_connected: true,
			studio_connected: true,
		});
	}

	let beacon_stop = Arc::new(AtomicBool::new(false));
	let beacon_served = Arc::new(AtomicBool::new(false));
	let beacon_handle = if wait_ms > 0
		&& clients_notified == 0
		&& target.port != DEFAULT_PLUGIN_PORT
		&& server::is_port_free("127.0.0.1", DEFAULT_PLUGIN_PORT)
	{
		spawn_redirect_beacon(target.clone(), beacon_stop.clone(), beacon_served.clone())
	} else {
		None
	};

	let mut studio_connected = false;
	if wait_ms > 0 {
		let deadline = Instant::now() + Duration::from_millis(wait_ms.min(30_000));
		let target_server_up = initial_status.is_some();

		while Instant::now() < deadline {
			if let Some(status) = client_util::fetch_daemon_status(&target_session) {
				if !status.clients.is_empty() {
					studio_connected = true;
					break;
				}
			} else if !target_server_up && beacon_served.load(Ordering::Relaxed) {
				break;
			}
			thread::sleep(Duration::from_millis(150));
		}
	}

	beacon_stop.store(true, Ordering::Relaxed);
	if let Some(handle) = beacon_handle {
		let _ = handle.join();
	}

	Ok(SwitchReport {
		ok: true,
		host: target.host,
		port: target.port,
		address,
		nonce: target.nonce,
		place_ids: target.place_ids,
		game_id: target.game_id,
		place_name: target.place_name,
		from_port: target.from_port,
		force: target.force,
		sessions_notified,
		clients_notified,
		beacon_served: beacon_served.load(Ordering::Relaxed),
		already_connected: false,
		studio_connected,
	})
}
