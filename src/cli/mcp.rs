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
	path::PathBuf,
	thread,
	time::{Duration, Instant},
};

use crate::{
	cli::{
		audit_assets, check, client_util, consent, diff, exec, pull, pull_instance, push, save, serve, status, stop,
		sync_file,
	},
	config::Config,
	ext::PathExt,
	plugin_target,
	project::{self, Project},
	server, sessions,
};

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
		let stdout = io::stdout();
		let mut out = stdout.lock();
		let mut active_project = self.project;

		for line in stdin.lock().lines() {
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
					writeln!(out, "{}", serde_json::to_string(&resp)?)?;
					out.flush()?;
					continue;
				}
			};

			// Notifications (no id) require no response
			let Some(id) = req.id else {
				continue;
			};

			let response = handle_rpc_request(id, &req.method, &req.params, &mut active_project);
			writeln!(out, "{}", serde_json::to_string(&response)?)?;
			out.flush()?;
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
		"initialize" => RpcResponse {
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
				}
			})),
			error: None,
		},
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

			match dispatch_tool(tool_name, &args, default_project) {
				Ok((val, is_error)) => RpcResponse {
					jsonrpc: "2.0",
					id,
					result: Some(json!({
						"content": [{
							"type": "text",
							"text": serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string())
						}],
						"isError": is_error
					})),
					error: None,
				},
				Err(err) => RpcResponse {
					jsonrpc: "2.0",
					id,
					result: Some(json!({
						"content": [{
							"type": "text",
							"text": serde_json::to_string_pretty(&json!({
								"ok": false,
								"error": err.to_string()
							})).unwrap_or_default()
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

fn opt_path(args: &Value, key: &str, default_project: Option<&PathBuf>) -> Option<PathBuf> {
	opt_str(args, key)
		.map(PathBuf::from)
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
	args.get("timeout")
		.and_then(Value::as_u64)
		.unwrap_or(default_secs)
		.saturating_mul(1000)
		.clamp(1000, 120_000)
}

fn dispatch_tool(name: &str, args: &Value, default_project: &mut Option<PathBuf>) -> Result<(Value, bool)> {
	let project = opt_path(args, "project", default_project.as_ref());
	let session = opt_str(args, "session");
	let host = opt_str(args, "host");
	let port = opt_u16(args, "port");

	match name {
		"polaris_status" => {
			let report = status::collect_status(project, session, host, port)?;
			let ok = report.ok;
			Ok((serde_json::to_value(report)?, !ok))
		}
		"polaris_list" => {
			let all = sessions::get_all()?;
			let list: Vec<Value> = all
				.into_iter()
				.map(|(id, s)| {
					let running = crate::util::process_exists(s.pid);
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
					json!({
						"id": id,
						"pid": s.pid,
						"port": s.port,
						"address": address,
						"project": s.project,
						"projects": s.projects,
						"projectName": status.as_ref().map(|st| st.project_name.clone()),
						"running": running,
						"healthy": status.is_some(),
						"studioConnected": status.as_ref().is_some_and(|st| !st.clients.is_empty()),
						"clients": status.as_ref().map(|st| st.clients.clone()).unwrap_or_default(),
						"placeId": status.as_ref().and_then(|st| st.place_id),
						"gameId": status.as_ref().and_then(|st| st.game_id),
						"studioMode": status.as_ref().map(|st| st.studio_mode.clone()),
					})
				})
				.collect();
			Ok((json!({ "ok": true, "sessions": list }), false))
		}
		"polaris_push" => {
			let project_path = client_util::resolve_optional_project(project);
			let target = client_util::resolve_target(project_path.as_deref(), session, host, port)?;
			let mode = opt_str(args, "mode").unwrap_or_else(|| String::from("edit"));
			let val = push::run_push(
				&target,
				opt_bool(args, "scriptsOnly"),
				opt_bool(args, "validate").unwrap_or(true),
				opt_bool(args, "dryRun").unwrap_or(false),
				opt_bool(args, "force").unwrap_or(false),
				&mode,
				opt_timeout_ms(args, 15),
			)?;
			let ok = val["ok"].as_bool().unwrap_or(false);
			Ok((val, !ok))
		}
		"polaris_pull" => {
			let project_path = client_util::resolve_optional_project(project);
			let target = client_util::resolve_target(project_path.as_deref(), session, host, port)?;
			let val = pull::run_pull(
				&target,
				opt_bool(args, "scriptsOnly"),
				opt_bool(args, "dryRun").unwrap_or(false),
				opt_timeout_ms(args, 20),
			)?;
			let ok = val["ok"].as_bool().unwrap_or(false);
			Ok((val, !ok))
		}
		"polaris_diff" => {
			let project_path = client_util::resolve_optional_project(project);
			let target = client_util::resolve_target(project_path.as_deref(), session, host, port)?;
			let val = diff::run_diff(&target, opt_bool(args, "scriptsOnly"), opt_timeout_ms(args, 20))?;
			let ok = val["ok"].as_bool().unwrap_or(false);
			Ok((val, !ok))
		}
		"polaris_sync_file" => {
			let file = opt_str(args, "file").ok_or_else(|| anyhow::anyhow!("Missing required argument 'file'"))?;
			let project_path = client_util::resolve_optional_project(project);
			let target = client_util::resolve_target(project_path.as_deref(), session, host, port)?;
			let val = sync_file::run_sync_file(
				&target,
				PathBuf::from(file),
				opt_str(args, "direction").as_deref().unwrap_or("push"),
				opt_str(args, "expectedHash"),
				opt_bool(args, "force").unwrap_or(false),
				opt_bool(args, "validate").unwrap_or(true),
				opt_timeout_ms(args, 15),
			)?;
			let ok = val["ok"].as_bool().unwrap_or(false);
			Ok((val, !ok))
		}
		"polaris_exec" => {
			let code = opt_str(args, "code").ok_or_else(|| anyhow::anyhow!("Missing required argument 'code'"))?;
			let mode = opt_str(args, "mode").unwrap_or_else(|| String::from("edit"));
			let project_path = client_util::resolve_optional_project(project);
			let target = client_util::resolve_target(project_path.as_deref(), session, host, port)?;
			let res = exec::run_exec(
				&target,
				&code,
				&mode,
				opt_timeout_ms(args, 15),
				true,
				opt_bool(args, "validate").unwrap_or(true),
				false,
			)?;
			let ok = res.ok;
			Ok((serde_json::to_value(res)?, !ok))
		}
		"polaris_check" => {
			let target = opt_str(args, "target").map(PathBuf::from).or(project);
			let report = check::run_check(target)?;
			let ok = report.ok;
			Ok((serde_json::to_value(report)?, !ok))
		}
		"polaris_audit_assets" => {
			let report = audit_assets::run_audit(
				project,
				opt_bool(args, "studio").unwrap_or(false),
				opt_timeout_ms(args, 30),
				session,
				host,
				port,
			)?;
			let ok = report.ok;
			Ok((serde_json::to_value(report)?, !ok))
		}
		"polaris_consent" => {
			let project_path = client_util::resolve_optional_project(project);
			let target = client_util::resolve_target(project_path.as_deref(), session, host, port)?;
			let decision = opt_str(args, "decision");
			let val = consent::run_consent(&target, decision.as_deref())?;
			Ok((val, false))
		}
		"polaris_pull_instance" => {
			let instance_path = opt_str(args, "instancePath")
				.ok_or_else(|| anyhow::anyhow!("Missing required argument 'instancePath'"))?;
			let output =
				opt_str(args, "output").ok_or_else(|| anyhow::anyhow!("Missing required argument 'output'"))?;
			let project_path = client_util::resolve_optional_project(project);
			let target = client_util::resolve_target(project_path.as_deref(), session, host, port)?;
			let val = pull_instance::run_pull_instance(
				&target,
				&instance_path,
				PathBuf::from(output),
				opt_timeout_ms(args, 30),
			)?;
			let ok = val["ok"].as_bool().unwrap_or(false);
			Ok((val, !ok))
		}
		"polaris_save" => {
			let project_path = client_util::resolve_optional_project(project);
			let target = client_util::resolve_target(project_path.as_deref(), session, host, port)?;
			let notes = opt_str(args, "notes");
			let allow_shortcut = opt_bool(args, "allowShortcut").unwrap_or(true);
			let val = save::run_save(&target, notes.as_deref(), allow_shortcut, opt_timeout_ms(args, 20))?;
			let ok = val["ok"].as_bool().unwrap_or(false);
			Ok((val, !ok))
		}
		"polaris_switch_project" => {
			let raw_project =
				opt_str(args, "project").ok_or_else(|| anyhow::anyhow!("Missing required argument 'project'"))?;
			let val = switch_project(
				PathBuf::from(raw_project),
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
			let ok = val["ok"].as_bool().unwrap_or(false);
			Ok((val, !ok))
		}
		"polaris_set_port" => {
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
			Ok((serde_json::to_value(report)?, !ok))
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
		let client = client_util::http_client(3000)?;
		let reg_resp = client_util::with_headers(
			client.post(format!("{address}/routes/register")).json(&json!({
				"project": resolved,
				"scriptsOnly": scripts_only_override,
			})),
			&target,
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
	json!([
		{
			"name": "polaris_status",
			"description": "Verify real Roblox Studio connection, placeId/gameId match against default.project.json, Team Create state, pending consent prompts and Luau validation errors.",
			"inputSchema": {
				"type": "object",
				"properties": {
					"project": { "type": "string", "description": "Optional project directory or .project.json path" },
					"session": { "type": "string" },
					"host": { "type": "string" },
					"port": { "type": "integer" }
				}
			}
		},
		{
			"name": "polaris_list",
			"description": "List all active Polaris daemon sessions, ports, PIDs and mounted projects.",
			"inputSchema": { "type": "object", "properties": {} }
		},
		{
			"name": "polaris_push",
			"description": "One-shot push of local disk changes to Studio with real Studio `loadstring` compilation check (catches >200 local register limit), SHA-256 sync verification (`inSync`, `mismatched`), and `IN_PLAY_MODE` safety block.",
			"inputSchema": {
				"type": "object",
				"properties": {
					"project": { "type": "string" },
					"mode": { "type": "string", "enum": ["edit", "server", "client"], "default": "edit", "description": "Target Studio mode (`edit` required; blocked with IN_PLAY_MODE during Playtest)" },
					"scriptsOnly": { "type": "boolean", "description": "Only push Luau scripts; leave UI, PBR models and audio untouched" },
					"dryRun": { "type": "boolean" },
					"validate": { "type": "boolean", "default": true, "description": "Validate syntax offline AND compile with real Studio loadstring before ACK" },
					"force": { "type": "boolean" },
					"timeout": { "type": "integer", "default": 15 }
				}
			}
		},
		{
			"name": "polaris_pull",
			"description": "One-shot pull of changes from Roblox Studio back to local disk.",
			"inputSchema": {
				"type": "object",
				"properties": {
					"project": { "type": "string" },
					"scriptsOnly": { "type": "boolean" },
					"dryRun": { "type": "boolean" },
					"timeout": { "type": "integer", "default": 20 }
				}
			}
		},
		{
			"name": "polaris_diff",
			"description": "Compute live differences between disk and the connected Roblox Studio place without modifying either side.",
			"inputSchema": {
				"type": "object",
				"properties": {
					"project": { "type": "string" },
					"scriptsOnly": { "type": "boolean" },
					"timeout": { "type": "integer", "default": 20 }
				}
			}
		},
		{
			"name": "polaris_sync_file",
			"description": "Atomically sync a single file between disk and Roblox Studio with SHA-256 checksum and drift conflict detection.",
			"inputSchema": {
				"type": "object",
				"required": ["file"],
				"properties": {
					"file": { "type": "string", "description": "Path to the file to sync" },
					"direction": { "type": "string", "enum": ["push", "pull", "auto"], "default": "push" },
					"expectedHash": { "type": "string", "description": "Optional SHA-256 checksum to guard against concurrent edits" },
					"force": { "type": "boolean", "default": false },
					"validate": { "type": "boolean", "default": true },
					"project": { "type": "string" },
					"timeout": { "type": "integer", "default": 15 }
				}
			}
		},
		{
			"name": "polaris_exec",
			"description": "Execute Luau code inside Roblox Studio (edit, server or client Playtest context) and return structured { ok, result, logs, error, traceback }.",
			"inputSchema": {
				"type": "object",
				"required": ["code"],
				"properties": {
					"code": { "type": "string", "description": "Luau source code to execute" },
					"mode": { "type": "string", "enum": ["edit", "server", "client"], "default": "edit" },
					"validate": { "type": "boolean", "default": true },
					"project": { "type": "string" },
					"timeout": { "type": "integer", "default": 15 }
				}
			}
		},
		{
			"name": "polaris_check",
			"description": "Offline Luau syntax pre-validator for a single file or entire project.",
			"inputSchema": {
				"type": "object",
				"properties": {
					"target": { "type": "string", "description": "File or project path" }
				}
			}
		},
		{
			"name": "polaris_audit_assets",
			"description": "Audit SoundId, MeshId, ColorMap, TextureId, Image and script asset references for broken, empty, placeholder, local-only or inaccessible assets.",
			"inputSchema": {
				"type": "object",
				"properties": {
					"project": { "type": "string" },
					"studio": { "type": "boolean", "default": false, "description": "Also verify asset permissions live in Studio" },
					"timeout": { "type": "integer", "default": 30 }
				}
			}
		},
		{
			"name": "polaris_consent",
			"description": "Inspect or answer a pending Studio plugin confirmation prompt without clicking in the UI.",
			"inputSchema": {
				"type": "object",
				"properties": {
					"decision": { "type": "string", "enum": ["accept", "reject"] },
					"project": { "type": "string" }
				}
			}
		},
		{
			"name": "polaris_pull_instance",
			"description": "Extract a specific instance subtree from connected Roblox Studio (e.g. game.StarterGui.OvergrownUI) to a .rbxmx or .rbxm file on disk.",
			"inputSchema": {
				"type": "object",
				"required": ["instancePath", "output"],
				"properties": {
					"instancePath": { "type": "string", "description": "Instance path in Studio (e.g. game.StarterGui.HUD)" },
					"output": { "type": "string", "description": "Output .rbxmx or .rbxm path on disk" },
					"project": { "type": "string" },
					"timeout": { "type": "integer", "default": 30 }
				}
			}
		},
		{
			"name": "polaris_save",
			"description": "Commit Team Create script drafts and trigger native Roblox Studio save with optional notes.",
			"inputSchema": {
				"type": "object",
				"properties": {
					"notes": { "type": "string", "description": "Optional save description / waypoint note" },
					"allowShortcut": { "type": "boolean", "default": true },
					"project": { "type": "string" },
					"timeout": { "type": "integer", "default": 20 }
				}
			}
		},
		{
			"name": "polaris_switch_project",
			"description": "Start, switch, or multiplex `polaris serve` for a project/port safely alongside other running Roblox Studio instances (auto-picks a free port if another Studio is already using the requested port, and never kills or hijacks other connected Studio windows unless forced).",
			"inputSchema": {
				"type": "object",
				"required": ["project"],
				"properties": {
					"project": { "type": "string", "description": "Target project directory or default.project.json path" },
					"port": { "type": "integer", "description": "Optional server port (defaults to project/polaris.toml port; auto-picks next free port if another Studio is connected there)" },
					"host": { "type": "string", "description": "Optional host (defaults to localhost)" },
					"scriptsOnly": { "type": "boolean", "description": "Serve in --scripts-only mode" },
					"multiplex": { "type": "boolean", "default": false, "description": "Mount into an existing daemon on the target port via /routes/register instead of spawning a new daemon" },
					"stopPrevious": { "type": "boolean", "default": false, "description": "Stop previous project's daemon if no other Studio window is still attached (default false for safe multi-Studio coexistence)" },
					"restart": { "type": "boolean", "default": false, "description": "Force restart even if already serving this project on the target port" },
					"switchPlugin": { "type": "boolean", "default": true, "description": "Automatically redirect the matching Roblox Studio plugin to the target host/port" },
					"placeName": { "type": "string", "description": "Optional place/file name filter (ideal when targeting one of several local .rbxl Studio windows)" },
					"fromPort": { "type": "integer", "description": "Optional current port filter to switch only the Studio window currently on that port" },
					"force": { "type": "boolean", "default": false, "description": "Force port takeover / plugin switch even if another Studio window is already connected" },
					"timeout": { "type": "integer", "default": 8 }
				}
			}
		},
		{
			"name": "polaris_set_port",
			"description": "Remotely change the port (and optional host) of a Roblox Studio plugin safely in multi-Studio setups. By default never hijacks Studio windows already connected to another project unless matched by placeId/gameId/placeName/fromPort or force=true.",
			"inputSchema": {
				"type": "object",
				"required": ["port"],
				"properties": {
					"port": { "type": "integer", "description": "Target Polaris server port (1-65535), e.g. 8003" },
					"host": { "type": "string", "default": "localhost", "description": "Optional target host (defaults to localhost)" },
					"placeId": { "type": "integer", "description": "Optional PlaceId filter when multiple Studio windows are open" },
					"gameId": { "type": "integer", "description": "Optional GameId/UniverseId filter when multiple Studio windows are open" },
					"placeName": { "type": "string", "description": "Optional place or .rbxl file name filter when multiple local Studio windows are open" },
					"fromPort": { "type": "integer", "description": "Optional filter to switch only the Studio window currently connected to this port" },
					"force": { "type": "boolean", "default": false, "description": "Force switch even on Studio windows already connected to another project" },
					"timeout": { "type": "integer", "default": 5, "description": "Seconds to wait for Studio to switch and connect (0 = fire-and-forget)" }
				}
			}
		}
	])
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn mcp_initialize_and_tools_list_return_valid_jsonrpc() {
		let mut default_project = None;
		let init = handle_rpc_request(json!(1), "initialize", &json!({}), &mut default_project);
		assert!(init.error.is_none());
		assert_eq!(init.result.unwrap()["serverInfo"]["name"], "polaris");

		let tools = handle_rpc_request(json!(2), "tools/list", &json!({}), &mut default_project);
		assert!(tools.error.is_none());
		let arr = tools.result.unwrap()["tools"].as_array().unwrap().clone();
		assert!(arr.len() >= 13);
		assert!(arr.iter().any(|t| t["name"] == "polaris_switch_project"));
	}
}
