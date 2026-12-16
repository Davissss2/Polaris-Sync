use anyhow::{Context, Result};
use log::{debug, trace, warn};
use serde::{Deserialize, Serialize};
use std::{
	collections::HashMap,
	fs,
	path::{Path, PathBuf},
	process, thread,
};

use crate::util;

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Session {
	pub pid: u32,
	pub host: Option<String>,
	pub port: Option<u16>,
	/// Project file served by this session
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub project: Option<PathBuf>,
	/// Additional projects served by a multi-project router session
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub projects: Vec<PathBuf>,
}

fn normalize_project_key(path: &Path) -> String {
	let canon = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
	let raw = canon.to_string_lossy();
	let stripped = raw
		.strip_prefix(r"\\?\")
		.or_else(|| raw.strip_prefix("//?/"))
		.unwrap_or(&raw)
		.replace('\\', "/");
	if cfg!(target_os = "windows") {
		stripped.to_ascii_lowercase()
	} else {
		stripped
	}
}

impl Session {
	pub fn get_address(&self) -> Option<String> {
		if let Some(host) = &self.host {
			if let Some(port) = self.port {
				return Some(format!("http://{host}:{port}"));
			}
		}

		None
	}

	pub fn serves_project(&self, project_path: &Path) -> bool {
		let target_key = normalize_project_key(project_path);

		let matches = |p: &PathBuf| normalize_project_key(p) == target_key;

		self.project.as_ref().is_some_and(matches) || self.projects.iter().any(matches)
	}

	/// Returns true when this multi-project/workspace session serves sibling projects
	/// under the same workspace parent folder (e.g. `games/`) as `project_path`.
	pub fn serves_workspace_sibling(&self, project_path: &Path) -> bool {
		if self.projects.len() <= 1 {
			return false;
		}
		let Some(target_ws) = project_path.parent().and_then(|p| p.parent()) else {
			return false;
		};
		let target_ws_key = normalize_project_key(target_ws);
		self.projects.iter().any(|p| {
			p.parent()
				.and_then(|dir| dir.parent())
				.is_some_and(|ws| normalize_project_key(ws) == target_ws_key)
		})
	}
}

#[derive(Serialize, Deserialize, Debug)]
struct Sessions {
	last_session: String,
	active_sessions: HashMap<String, Session>,
}

fn get_sessions() -> Result<Sessions> {
	let path = util::get_data_dir()?.join("sessions.toml");

	if path.exists() {
		match toml::from_str(&fs::read_to_string(&path)?) {
			Ok(sessions) => return Ok(sessions),
			Err(_) => warn!("Session data file is corrupted! Creating new one.."),
		}
	}

	let sessions = Sessions {
		last_session: String::new(),
		active_sessions: HashMap::new(),
	};

	fs::write(path, toml::to_string(&sessions)?)?;

	Ok(sessions)
}

/// Path to the dedicated `polaris serve` PID file (`~/.polaris/polaris-serve.pid`).
/// Only `polaris serve` daemons are tracked here; `polaris mcp` is never listed.
pub fn serve_pid_file() -> Result<PathBuf> {
	Ok(util::get_data_dir()?.join("polaris-serve.pid"))
}

/// Reads live `polaris serve` PIDs from `polaris-serve.pid`.
pub fn read_serve_pids() -> Result<Vec<u32>> {
	let path = serve_pid_file()?;
	if !path.exists() {
		return Ok(Vec::new());
	}
	let raw = fs::read_to_string(&path)?;
	let mut pids = Vec::new();
	for line in raw.lines() {
		if let Ok(pid) = line.trim().parse::<u32>() {
			if util::process_exists(pid) && !util::is_mcp_process(pid) && !pids.contains(&pid) {
				pids.push(pid);
			}
		}
	}
	Ok(pids)
}

fn sync_serve_pid_file(sessions: &Sessions) {
	let Ok(path) = serve_pid_file() else {
		return;
	};
	let mut pids: Vec<u32> = sessions
		.active_sessions
		.values()
		.map(|s| s.pid)
		.filter(|&pid| util::process_exists(pid))
		.collect();
	pids.sort_unstable();
	pids.dedup();

	if pids.is_empty() {
		let _ = fs::remove_file(path);
	} else {
		let content = pids.iter().map(|p| p.to_string()).collect::<Vec<_>>().join("\n");
		let _ = fs::write(path, format!("{content}\n"));
	}
}

fn set_sessions(sessions: &Sessions) -> Result<()> {
	let path = util::get_data_dir()?.join("sessions.toml");

	fs::write(path, toml::to_string(sessions)?)?;
	sync_serve_pid_file(sessions);

	Ok(())
}

pub fn add(
	id: Option<String>,
	host: Option<String>,
	port: Option<u16>,
	pid: u32,
	run_async: bool,
	project: Option<PathBuf>,
) -> Result<()> {
	add_with_projects(id, host, port, pid, run_async, project, Vec::new())
}

pub fn add_with_projects(
	id: Option<String>,
	host: Option<String>,
	port: Option<u16>,
	pid: u32,
	run_async: bool,
	project: Option<PathBuf>,
	projects: Vec<PathBuf>,
) -> Result<()> {
	let mut sessions = get_sessions()?;

	// Synchronously purge dead/orphaned PIDs before registering a new session
	// (critical on Windows where ctrl-c handlers do not always run)
	sessions.active_sessions.retain(|_, s| util::process_exists(s.pid));
	if !sessions.active_sessions.contains_key(&sessions.last_session) {
		sessions.last_session = sessions.active_sessions.keys().next().cloned().unwrap_or_default();
	}

	let session = Session {
		host,
		port,
		pid,
		project,
		projects,
	};
	let id = id.unwrap_or(generate_id(&sessions));

	sessions.last_session.clone_from(&id);
	sessions.active_sessions.insert(id, session.clone());

	set_sessions(&sessions)?;

	if !run_async {
		ctrlc::set_handler(move || {
			match remove(&session) {
				Ok(()) => trace!("Session entry removed"),
				Err(err) => warn!("Failed to remove session entry: {err}"),
			}

			process::exit(0);
		})?;
	}

	// Schedule manual cleanup of old sessions
	// as ctrlc handler does not work on Windows,
	// on UNIX cleanup will remove crashed sessions
	thread::spawn(move || match cleanup(sessions) {
		Ok(()) => debug!("Session cleanup completed"),
		Err(err) => warn!("Failed to cleanup sessions: {err}"),
	});

	Ok(())
}

pub fn get(id: Option<String>, host: Option<String>, port: Option<u16>) -> Result<Option<Session>> {
	let _ = purge_dead();
	let sessions = get_sessions()?;

	if id.is_none() && host.is_none() && port.is_none() {
		return Ok(sessions.active_sessions.get(&sessions.last_session).cloned());
	} else if let Some(id) = id {
		return Ok(sessions.active_sessions.get(&id).cloned());
	}

	for (_, session) in sessions.active_sessions {
		let host_ok = host.is_none() || session.host == host;
		let port_ok = port.is_none() || session.port == port;
		if host_ok && port_ok {
			return Ok(Some(session));
		}
	}

	Ok(None)
}

/// Returns all active sessions serving `project_path` (or its workspace sibling folder),
/// ordered with exact matches first and multi-project workspace daemons prioritized deterministically.
pub fn find_all_for_project(project_path: &Path) -> Result<Vec<(String, Session)>> {
	let active = purge_dead()?;
	let mut exact: Vec<(String, Session)> = Vec::new();
	let mut sibling_ws: Vec<(String, Session)> = Vec::new();

	for (id, s) in active {
		if s.serves_project(project_path) {
			exact.push((id, s));
		} else if s.serves_workspace_sibling(project_path) {
			sibling_ws.push((id, s));
		}
	}

	exact.sort_by(|a, b| b.1.projects.len().cmp(&a.1.projects.len()).then_with(|| a.0.cmp(&b.0)));
	sibling_ws.sort_by(|a, b| b.1.projects.len().cmp(&a.1.projects.len()).then_with(|| a.0.cmp(&b.0)));
	exact.extend(sibling_ws);
	Ok(exact)
}

/// Finds a running session serving `project_path`, preferring alive processes and workspace daemons.
pub fn find_for_project(project_path: &Path) -> Result<Option<(String, Session)>> {
	Ok(find_all_for_project(project_path)?.into_iter().next())
}

/// Finds a running serve session bound to `port`.
pub fn find_by_port(port: u16) -> Result<Option<(String, Session)>> {
	let active = purge_dead()?;
	Ok(active.into_iter().find(|(_, s)| s.port == Some(port)))
}

/// Removes any session entries belonging to `pid` (called on clean `/stop` shutdown).
pub fn remove_by_pid(pid: u32) -> Result<()> {
	let mut sessions = get_sessions()?;
	let before = sessions.active_sessions.len();
	sessions.active_sessions.retain(|_, s| s.pid != pid);
	if !sessions.active_sessions.contains_key(&sessions.last_session) {
		sessions.last_session = sessions.active_sessions.keys().next().cloned().unwrap_or_default();
	}
	if sessions.active_sessions.len() != before {
		set_sessions(&sessions)?;
	}
	Ok(())
}

pub fn get_multiple(ids: &Vec<String>) -> Result<HashMap<String, Session>> {
	let sessions = get_sessions()?;

	let mut result = HashMap::new();

	for id in ids {
		if let Some(session) = sessions.active_sessions.get(id) {
			result.insert(id.to_owned(), session.to_owned());
		}
	}

	Ok(result)
}

/// Synchronously purges dead/zombie session entries from `sessions.toml` and
/// returns the cleaned active sessions map.
pub fn purge_dead() -> Result<HashMap<String, Session>> {
	let mut sessions = get_sessions()?;
	let before = sessions.active_sessions.len();

	sessions.active_sessions.retain(|_, s| util::process_exists(s.pid));
	if !sessions.active_sessions.contains_key(&sessions.last_session) {
		sessions.last_session = sessions.active_sessions.keys().next().cloned().unwrap_or_default();
	}

	if sessions.active_sessions.len() != before {
		set_sessions(&sessions)?;
	}

	Ok(sessions.active_sessions)
}

pub fn get_all() -> Result<HashMap<String, Session>> {
	purge_dead()
}

pub fn remove(session: &Session) -> Result<()> {
	let mut sessions = get_sessions()?;

	let id = sessions
		.active_sessions
		.iter()
		.find_map(|(i, s)| if s == session { Some(i.clone()) } else { None })
		.context("Session not found")?;

	sessions.active_sessions.remove(&id);

	if sessions.last_session == id {
		if let Some((session_id, _)) = sessions.active_sessions.iter().next() {
			sessions.last_session.clone_from(session_id);
		} else {
			sessions.last_session = String::new();
		}
	}

	set_sessions(&sessions)?;

	Ok(())
}

pub fn remove_multiple(ids: &Vec<String>) -> Result<()> {
	let mut sessions = get_sessions()?;

	for id in ids {
		sessions.active_sessions.remove(id);
	}

	sessions.last_session = sessions.active_sessions.keys().next().cloned().unwrap_or_default();

	set_sessions(&sessions)?;

	Ok(())
}

pub fn remove_all() -> Result<()> {
	let sessions = Sessions {
		last_session: String::new(),
		active_sessions: HashMap::new(),
	};

	set_sessions(&sessions)?;

	Ok(())
}

fn cleanup(mut sessions: Sessions) -> Result<()> {
	let mut did_remove = false;

	for (id, session) in sessions.active_sessions.clone() {
		if !util::process_exists(session.pid) {
			sessions.active_sessions.remove(&id);
			did_remove = true;
		}
	}

	if did_remove {
		set_sessions(&sessions)?;
	}

	Ok(())
}

fn generate_id(sessions: &Sessions) -> String {
	let mut index = 0;

	loop {
		let id = index.to_string();

		if !sessions.active_sessions.contains_key(&id) {
			return id;
		}

		index += 1;
	}
}

/// Persisted configuration of the last real (non-`--live`) daemon launch so
/// any MCP tool can auto-recover the exact `--workspace` / `--scripts-only`
/// daemon after a reboot or daemon crash.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LastDaemonConfig {
	/// `"workspace"`, `"project"`, or `"multi"`
	pub mode: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub workspace: Option<PathBuf>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub project: Option<PathBuf>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub multi: Vec<PathBuf>,
	#[serde(default = "default_scripts_only")]
	pub scripts_only: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub host: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub port: Option<u16>,
	#[serde(default)]
	pub no_validate: bool,
}

fn default_scripts_only() -> bool {
	true
}

pub fn last_daemon_file() -> Result<PathBuf> {
	Ok(util::get_data_dir()?.join("last_daemon.json"))
}

pub fn save_last_daemon(cfg: &LastDaemonConfig) -> Result<()> {
	let path = last_daemon_file()?;
	if let Some(parent) = path.parent() {
		fs::create_dir_all(parent)?;
	}
	let json = serde_json::to_string_pretty(cfg)? + "\n";
	let tmp = path.with_extension("json.tmp");
	fs::write(&tmp, json)?;
	let _ = fs::rename(&tmp, &path).or_else(|_| {
		let res = fs::copy(&tmp, &path).map(|_| ());
		let _ = fs::remove_file(&tmp);
		res
	});
	Ok(())
}

pub fn load_last_daemon() -> Option<LastDaemonConfig> {
	let path = last_daemon_file().ok()?;
	let raw = fs::read_to_string(path).ok()?;
	serde_json::from_str::<LastDaemonConfig>(&raw).ok()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn last_daemon_config_roundtrip() {
		let cfg = LastDaemonConfig {
			mode: String::from("workspace"),
			workspace: Some(PathBuf::from("C:/Games/games")),
			project: None,
			multi: Vec::new(),
			scripts_only: true,
			host: Some(String::from("localhost")),
			port: Some(8000),
			no_validate: false,
		};
		let raw = serde_json::to_string(&cfg).unwrap();
		let parsed: LastDaemonConfig = serde_json::from_str(&raw).unwrap();
		assert_eq!(parsed, cfg);
	}
}
