use anyhow::{bail, Result};
use clap::Parser;
use colored::Colorize;
use serde_json::{json, Value};
use std::{fs, path::PathBuf};

use crate::{
	argon_info, argon_warn,
	cli::{client_util, exec, Cli},
	project, sessions,
};

/// Bind a Roblox placeId / gameId to a project's `default.project.json` and hot-reload any running daemon
#[derive(Parser)]
pub struct Bind {
	/// Project directory or `.project.json` file (defaults to current directory)
	#[arg()]
	project: Option<PathBuf>,

	/// Project path (alias for positional `<PROJECT>`)
	#[arg(long = "project", value_name = "PATH", conflicts_with = "project")]
	project_flag: Option<PathBuf>,

	/// Roblox PlaceId to bind to this project
	#[arg(long = "place-id")]
	place_id: Option<u64>,

	/// Roblox GameId (UniverseId) to bind to this project
	#[arg(long = "game-id")]
	game_id: Option<u64>,

	/// Auto-detect PlaceId and GameId from the currently connected Roblox Studio window
	#[arg(long = "from-studio")]
	from_studio: bool,

	/// Replace existing `placeIds` list instead of appending
	#[arg(long)]
	replace: bool,

	/// Session identifier (for auto-detecting from Studio and hot-reloading daemon)
	#[arg(short = 's', long)]
	session: Option<String>,

	/// Server host name
	#[arg(short = 'H', long)]
	host: Option<String>,

	/// Server port
	#[arg(short = 'P', long)]
	port: Option<u16>,
}

impl Bind {
	pub fn main(self) -> Result<()> {
		let res = run_bind(
			self.project.or(self.project_flag),
			self.place_id,
			self.game_id,
			self.from_studio,
			self.replace,
			self.session,
			self.host,
			self.port,
		)?;

		if Cli::json() {
			println!("{}", serde_json::to_string_pretty(&res)?);
			return Ok(());
		}

		argon_info!(
			"Bound {} -> placeIds={} gameId={} (daemonReloaded={})",
			res["project"].as_str().unwrap_or("?").bold(),
			res["placeIds"],
			res["gameId"],
			res["daemonReloaded"].as_bool().unwrap_or(false)
		);
		Ok(())
	}
}

#[allow(clippy::too_many_arguments)]
pub fn run_bind(
	raw_project: Option<PathBuf>,
	mut place_id: Option<u64>,
	mut game_id: Option<u64>,
	from_studio: bool,
	replace: bool,
	session: Option<String>,
	host: Option<String>,
	port: Option<u16>,
) -> Result<Value> {
	let project_path = project::resolve(raw_project.unwrap_or_default())?;
	if !project_path.exists() {
		bail!("Project file not found: {}", project_path.display());
	}

	let need_studio = from_studio || (place_id.is_none() && game_id.is_none());
	let mut detected_from_studio = false;

	if need_studio {
		let target = client_util::resolve_target(Some(&project_path), session.clone(), host.clone(), port)
			.or_else(|_| client_util::resolve_target(None, session.clone(), host.clone(), port))?;

		if let Some(status) = client_util::fetch_daemon_status(&target) {
			if place_id.is_none() {
				place_id = status.place_id.filter(|&id| id != 0);
			}
			if game_id.is_none() {
				game_id = status.game_id.filter(|&id| id != 0);
			}
		}

		if place_id.is_none() && game_id.is_none() {
			let probe = "return { placeId = game.PlaceId, gameId = game.GameId, name = game.Name }";
			if let Ok(exec_res) = exec::run_exec(&target, probe, "edit", 5000, true, false, false) {
				if exec_res.ok {
					if let Some(pid) = exec_res
						.result
						.get("placeId")
						.and_then(Value::as_u64)
						.filter(|&id| id != 0)
					{
						place_id = Some(pid);
					}
					if let Some(gid) = exec_res
						.result
						.get("gameId")
						.and_then(Value::as_u64)
						.filter(|&id| id != 0)
					{
						game_id = Some(gid);
					}
				}
			}
		}

		if place_id.is_none() && game_id.is_none() {
			bail!(
				"Studio reported placeId=0 and gameId=0 (unpublished local place). Publish the place or pass `--place-id <ID>` explicitly."
			);
		}
		detected_from_studio = true;
	}

	let raw = fs::read_to_string(&project_path)?;
	let mut doc: Value = serde_json::from_str(&raw)?;
	let obj = doc
		.as_object_mut()
		.ok_or_else(|| anyhow::anyhow!("Project file root must be a JSON object"))?;

	// Preserve existing key spelling (`servePlaceIds` vs `placeIds`), defaulting to `servePlaceIds`
	let place_key = if obj.contains_key("placeIds") && !obj.contains_key("servePlaceIds") {
		"placeIds"
	} else {
		"servePlaceIds"
	};

	let mut ids: Vec<u64> = if replace {
		Vec::new()
	} else {
		obj.get(place_key)
			.and_then(Value::as_array)
			.map(|arr| arr.iter().filter_map(Value::as_u64).filter(|&id| id != 0).collect())
			.unwrap_or_default()
	};

	if let Some(pid) = place_id.filter(|&id| id != 0) {
		if !ids.contains(&pid) {
			ids.push(pid);
		}
		obj.insert(place_key.to_owned(), json!(ids));
	}

	if let Some(gid) = game_id.filter(|&id| id != 0) {
		obj.insert(String::from("gameId"), json!(gid));
	}

	let formatted = serde_json::to_string_pretty(&doc)? + "\n";
	fs::write(&project_path, formatted)?;

	// Notify any running Polaris daemon(s) to reload this project's route binding live
	let mut daemon_reloaded = false;
	let mut reloaded_addresses = Vec::new();
	let project_str = project_path.to_string_lossy().to_string();

	if let Ok(all) = sessions::get_all() {
		let client = client_util::shared_client();
		for (_sid, sess) in all {
			let Some(addr) = sess.get_address() else {
				continue;
			};
			let target = client_util::TargetSession {
				address: addr.clone(),
				project_header: None,
				session_id: None,
				pid: Some(sess.pid),
			};
			let reload_ok = client_util::with_headers_timeout(
				client
					.post(format!("{addr}/routes/reload"))
					.json(&json!({ "project": project_str })),
				&target,
				2000,
			)
			.send()
			.is_ok_and(|r| r.status().is_success());

			if reload_ok {
				daemon_reloaded = true;
				reloaded_addresses.push(addr);
			} else if sess.projects.len() > 1 {
				// Workspace daemon may not have mounted this newly added project yet
				let reg_ok = client_util::with_headers_timeout(
					client
						.post(format!("{addr}/routes/register"))
						.json(&json!({ "project": project_str })),
					&target,
					2000,
				)
				.send()
				.is_ok_and(|r| r.status().is_success());
				if reg_ok {
					daemon_reloaded = true;
					reloaded_addresses.push(addr);
				}
			}
		}
	} else {
		argon_warn!("Could not inspect active Polaris sessions for live reload");
	}

	let final_place_ids: Vec<u64> = doc
		.get(place_key)
		.and_then(Value::as_array)
		.map(|arr| arr.iter().filter_map(Value::as_u64).collect())
		.unwrap_or_default();
	let final_game_id = doc.get("gameId").and_then(Value::as_u64);

	Ok(json!({
		"ok": true,
		"project": project_str,
		"placeIds": final_place_ids,
		"gameId": final_game_id,
		"detectedFromStudio": detected_from_studio,
		"daemonReloaded": daemon_reloaded,
		"reloadedDaemons": reloaded_addresses,
	}))
}
