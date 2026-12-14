use anyhow::Result;
use clap::Parser;
use serde_json::{json, Value};
use std::{
	collections::HashSet,
	path::PathBuf,
	thread,
	time::{Duration, Instant},
};

#[cfg(target_os = "windows")]
use keybd_event::{KeyBondingInstance, KeyboardKey};
#[cfg(target_os = "macos")]
use std::process::Command;

use crate::{
	argon_error, argon_info,
	cli::{client_util, exec, Cli},
	studio,
};

/// Atomic Smoke Playtest: start Play for N seconds, capture Server/Client errors + warnings with stacktrace,
/// verify LocalPlayer spawned and did not fall into void (Y < void_y), then stop Play automatically.
#[derive(Parser)]
pub struct SmokePlay {
	/// Seconds to keep Playtest running before probing player and collecting logs (1..30)
	#[arg(short = 'd', long, default_value_t = 3.0)]
	duration: f64,

	/// Y coordinate threshold below which LocalPlayer is considered fallen into the void
	#[arg(long, default_value_t = -50.0, allow_hyphen_values = true)]
	void_y: f64,

	/// Maximum seconds to wait for Studio Playtest server/client bridges to connect
	#[arg(long, default_value_t = 15)]
	boot_timeout: u64,

	/// Maximum seconds to wait for Studio to return to Edit mode after stopping Play
	#[arg(long, default_value_t = 8)]
	stop_timeout: u64,

	/// Do not fail if LocalPlayer character did not spawn
	#[arg(long)]
	no_require_player: bool,

	/// Project path (for multi-project routing)
	#[arg(long)]
	project: Option<PathBuf>,

	/// Session identifier
	#[arg(short = 's', long)]
	session: Option<String>,

	/// Server host name
	#[arg(short = 'H', long)]
	host: Option<String>,

	/// Server port
	#[arg(short = 'P', long)]
	port: Option<u16>,
}

#[derive(Debug, Clone)]
pub struct SmokePlayOptions {
	pub duration_sec: f64,
	pub void_y: f64,
	pub boot_timeout_sec: u64,
	pub stop_timeout_sec: u64,
	pub require_player: bool,
}

impl Default for SmokePlayOptions {
	fn default() -> Self {
		Self {
			duration_sec: 3.0,
			void_y: -50.0,
			boot_timeout_sec: 15,
			stop_timeout_sec: 8,
			require_player: true,
		}
	}
}

impl SmokePlay {
	pub fn main(self) -> Result<()> {
		let project_path = client_util::resolve_optional_project(self.project);
		let target = client_util::resolve_target(project_path.as_deref(), self.session, self.host, self.port)?;
		let opts = SmokePlayOptions {
			duration_sec: self.duration,
			void_y: self.void_y,
			boot_timeout_sec: self.boot_timeout,
			stop_timeout_sec: self.stop_timeout,
			require_player: !self.no_require_player,
		};

		let value = run_smoke_play(&target, &opts)?;
		let ok = value.get("ok").and_then(Value::as_bool).unwrap_or(false);

		if Cli::json() {
			println!("{}", serde_json::to_string_pretty(&value)?);
			if !ok {
				std::process::exit(1);
			}
			return Ok(());
		}

		let server_errs = value["serverErrors"].as_array().map_or(0, Vec::len);
		let client_errs = value["clientErrors"].as_array().map_or(0, Vec::len);
		let warns = value["warnings"].as_array().map_or(0, Vec::len);
		let spawned = value["playerSpawned"].as_bool().unwrap_or(false);

		if ok {
			argon_info!(
				"Smoke playtest PASSED (serverErrors={}, clientErrors={}, warnings={}, playerSpawned={}, playerPos={})",
				server_errs,
				client_errs,
				warns,
				spawned,
				value["playerPos"]
			);
		} else {
			argon_error!(
				"Smoke playtest FAILED (serverErrors={}, clientErrors={}, warnings={}, playerSpawned={}, reasons={})",
				server_errs,
				client_errs,
				warns,
				spawned,
				value["failureReasons"]
			);
			std::process::exit(1);
		}

		Ok(())
	}
}

fn has_role(status: &client_util::DaemonStatus, role: &str) -> bool {
	status.client_roles.iter().any(|c| c.role.eq_ignore_ascii_case(role))
}

fn focus_target_studio(target_title: Option<&str>, action_label: &str) -> Result<()> {
	let studio_count = studio::count_windows().unwrap_or(1);

	#[cfg(any(target_os = "windows", target_os = "macos"))]
	{
		if !studio::is_running(None)? {
			anyhow::bail!("Roblox Studio window not found");
		}
		if let Some(title) = target_title {
			if let Err(err) = studio::focus(Some(title.to_owned())) {
				if studio_count > 1 {
					anyhow::bail!(
						"Refused to send {action_label} with {studio_count} Studio windows open because target window '{title}' could not be matched uniquely ({err})"
					);
				}
				studio::focus(None)?;
			}
		} else if studio_count > 1 {
			anyhow::bail!("Refused to send blind {action_label} while {studio_count} Roblox Studio windows are open");
		} else {
			studio::focus(None)?;
		}
		thread::sleep(Duration::from_millis(120));
		Ok(())
	}

	#[cfg(target_os = "linux")]
	{
		let _ = (target_title, action_label, studio_count);
		anyhow::bail!("Smoke playtest Studio shortcuts are not supported on Linux")
	}
}

fn send_play_shortcut(target_title: Option<&str>) -> Result<()> {
	focus_target_studio(target_title, "F5 (Play)")?;

	#[cfg(target_os = "windows")]
	{
		let mut kb = KeyBondingInstance::new().map_err(|e| anyhow::anyhow!("{e:?}"))?;
		kb.add_key(KeyboardKey::KeyF5);
		kb.launching();
		Ok(())
	}

	#[cfg(target_os = "macos")]
	{
		Command::new("osascript")
			.args(["-e", r#"tell application "System Events" to key code 96"#])
			.output()?;
		Ok(())
	}

	#[cfg(target_os = "linux")]
	{
		anyhow::bail!("Smoke playtest is not supported on Linux")
	}
}

fn send_stop_shortcut(target_title: Option<&str>) -> Result<()> {
	focus_target_studio(target_title, "Shift+F5 (Stop)")?;

	#[cfg(target_os = "windows")]
	{
		let mut kb = KeyBondingInstance::new().map_err(|e| anyhow::anyhow!("{e:?}"))?;
		kb.has_shift(true);
		kb.add_key(KeyboardKey::KeyF5);
		kb.launching();
		Ok(())
	}

	#[cfg(target_os = "macos")]
	{
		Command::new("osascript")
			.args([
				"-e",
				r#"tell application "System Events" to key code 96 using shift down"#,
			])
			.output()?;
		Ok(())
	}

	#[cfg(target_os = "linux")]
	{
		anyhow::bail!("Smoke playtest is not supported on Linux")
	}
}

fn clear_daemon_playtest_logs(target: &client_util::TargetSession) {
	let client = client_util::shared_client();
	let _ = client_util::with_headers_timeout(
		client.post(format!("{}/logs/ingest", target.address)).json(&json!({
			"role": "server",
			"clear": true,
			"entries": [],
		})),
		target,
		2000,
	)
	.send();
}

fn fetch_logs_for_mode(target: &client_util::TargetSession, mode: &str, timeout_ms: u64) -> Vec<Value> {
	let client = client_util::shared_client();
	let resp = match client_util::with_headers_timeout(
		client.post(format!("{}/logs", target.address)).json(&json!({
			"level": "warn",
			"limit": 200,
			"clear": false,
			"mode": mode,
			"timeoutMs": timeout_ms,
		})),
		target,
		timeout_ms + 2000,
	)
	.send()
	{
		Ok(r) => r,
		Err(_) => return Vec::new(),
	};

	let Ok(val) = resp.json::<Value>() else {
		return Vec::new();
	};
	val.get("logs").and_then(Value::as_array).cloned().unwrap_or_default()
}

fn build_player_probe_luau(void_y: f64) -> String {
	format!(
		r#"
local Players = game:GetService("Players")
local lp = Players.LocalPlayer or Players:GetPlayers()[1]
local function r2(n)
	return math.floor(n * 100 + 0.5) / 100
end
local res = {{
	hasPlayer = lp ~= nil,
	playerName = lp and lp.Name or nil,
	spawned = false,
	fellToVoid = false,
}}
if lp then
	local char = lp.Character
	if not char then
		local deadline = os.clock() + 0.5
		while not lp.Character and os.clock() < deadline do
			task.wait(0.05)
		end
		char = lp.Character
	end
	if char then
		local hrp = char:FindFirstChild("HumanoidRootPart")
			or char.PrimaryPart
			or char:FindFirstChildWhichIsA("BasePart")
		local hum = char:FindFirstChildOfClass("Humanoid")
		if hrp and hrp:IsA("BasePart") then
			local p = hrp.Position
			res.spawned = true
			res.playerPos = {{ x = r2(p.X), y = r2(p.Y), z = r2(p.Z) }}
			res.fellToVoid = p.Y < ({void_y})
		end
		if hum then
			res.humanoidHealth = r2(hum.Health)
			local okState, st = pcall(function() return hum:GetState().Name end)
			if okState then
				res.humanoidState = st
			end
		end
	end
end
return res
"#
	)
}

fn push_dedup_logs(
	entries: Vec<Value>,
	default_role: &str,
	seen: &mut HashSet<(String, String, String)>,
	server_errors: &mut Vec<Value>,
	client_errors: &mut Vec<Value>,
	warnings: &mut Vec<Value>,
) {
	for mut entry in entries {
		let level = entry
			.get("level")
			.and_then(Value::as_str)
			.unwrap_or("warn")
			.to_ascii_lowercase();
		let msg = entry.get("msg").and_then(Value::as_str).unwrap_or("").to_owned();
		if msg.is_empty() {
			continue;
		}
		let role = entry
			.get("role")
			.and_then(Value::as_str)
			.filter(|s| !s.is_empty())
			.unwrap_or(default_role)
			.to_ascii_lowercase();

		let key = (role.clone(), level.clone(), msg);
		if !seen.insert(key) {
			continue;
		}

		if let Some(obj) = entry.as_object_mut() {
			obj.entry("role".to_owned())
				.or_insert_with(|| Value::String(role.clone()));
		}

		if level == "error" {
			if role == "client" {
				client_errors.push(entry);
			} else {
				server_errors.push(entry);
			}
		} else if level == "warn" {
			warnings.push(entry);
		}
	}
}

fn stop_play_and_wait(target: &client_util::TargetSession, target_title: Option<&str>, stop_timeout_sec: u64) -> bool {
	let _ = send_stop_shortcut(target_title);
	let deadline = Instant::now() + Duration::from_secs(stop_timeout_sec.clamp(2, 30));
	let retry_at = Instant::now() + Duration::from_millis(2500);
	let mut retried = false;

	while Instant::now() < deadline {
		thread::sleep(Duration::from_millis(150));
		if let Some(st) = client_util::fetch_daemon_status(target) {
			let playing = has_role(&st, "server") || has_role(&st, "client") || st.studio_mode == "play";
			if !playing {
				return true;
			}
		}
		if !retried && Instant::now() >= retry_at {
			retried = true;
			let _ = send_stop_shortcut(target_title);
		}
	}

	false
}

pub fn run_smoke_play(target: &client_util::TargetSession, opts: &SmokePlayOptions) -> Result<Value> {
	let duration_sec = opts.duration_sec.clamp(0.5, 30.0);
	let boot_timeout_sec = opts.boot_timeout_sec.clamp(3, 60);
	let stop_timeout_sec = opts.stop_timeout_sec.clamp(2, 30);

	let initial_status = match client_util::fetch_daemon_status(target) {
		Some(s) => s,
		None => {
			return Ok(json!({
				"ok": false,
				"errorCode": "DAEMON_UNREACHABLE",
				"error": format!("Polaris daemon at {} did not respond to /status", target.address),
				"serverErrors": [],
				"clientErrors": [],
				"warnings": [],
				"playerPos": null,
			}));
		}
	};

	if !has_role(&initial_status, "edit") {
		return Ok(json!({
			"ok": false,
			"errorCode": "STUDIO_NOT_CONNECTED",
			"error": "No Studio editor connected to run smoke playtest",
			"serverErrors": [],
			"clientErrors": [],
			"warnings": [],
			"playerPos": null,
		}));
	}

	if has_role(&initial_status, "server")
		|| has_role(&initial_status, "client")
		|| initial_status.studio_mode == "play"
	{
		return Ok(json!({
			"ok": false,
			"errorCode": "ALREADY_IN_PLAY_MODE",
			"error": "Roblox Studio is already in Play mode. Stop Playtest before running polaris_smoke_play.",
			"serverErrors": [],
			"clientErrors": [],
			"warnings": [],
			"playerPos": null,
		}));
	}

	let target_title = initial_status
		.client_roles
		.iter()
		.find(|c| c.role.eq_ignore_ascii_case("edit"))
		.map(|c| c.name.clone())
		.or_else(|| initial_status.clients.first().cloned())
		.filter(|s| !s.trim().is_empty());

	clear_daemon_playtest_logs(target);

	let started_at = Instant::now();
	if let Err(err) = send_play_shortcut(target_title.as_deref()) {
		return Ok(json!({
			"ok": false,
			"errorCode": "PLAY_START_FAILED",
			"error": err.to_string(),
			"serverErrors": [],
			"clientErrors": [],
			"warnings": [],
			"playerPos": null,
		}));
	}

	// Wait for Playtest server + client bridges to attach
	let boot_deadline = Instant::now() + Duration::from_secs(boot_timeout_sec);
	let mut server_connected = false;
	let mut client_connected = false;
	let mut first_role_at: Option<Instant> = None;

	while Instant::now() < boot_deadline {
		thread::sleep(Duration::from_millis(150));
		if let Some(st) = client_util::fetch_daemon_status(target) {
			server_connected = has_role(&st, "server");
			client_connected = has_role(&st, "client");
			if server_connected && client_connected {
				break;
			}
			if (server_connected || client_connected) && first_role_at.is_none() {
				first_role_at = Some(Instant::now());
			}
			// If one role connected, give the second role up to 2.5s before proceeding
			if let Some(t) = first_role_at {
				if t.elapsed() >= Duration::from_millis(2500) {
					break;
				}
			}
		}
	}
	let boot_time_ms = started_at.elapsed().as_millis() as u64;

	let mut failure_reasons: Vec<String> = Vec::new();
	let mut server_errors: Vec<Value> = Vec::new();
	let mut client_errors: Vec<Value> = Vec::new();
	let mut warnings: Vec<Value> = Vec::new();
	let mut seen_logs: HashSet<(String, String, String)> = HashSet::new();

	let mut player_spawned = false;
	let mut fell_to_void = false;
	let mut player_pos: Value = Value::Null;
	let mut player_name: Option<String> = None;
	let mut humanoid_health: Option<f64> = None;
	let mut humanoid_state: Option<String> = None;
	let mut probe_error: Option<String> = None;

	if !server_connected && !client_connected {
		failure_reasons.push(format!(
			"Timed out after {boot_timeout_sec}s waiting for Playtest server/client plugin bridge to connect"
		));
	} else {
		// Let the game run for `duration_sec`
		thread::sleep(Duration::from_secs_f64(duration_sec));

		// Re-check connected roles right before probing
		if let Some(st) = client_util::fetch_daemon_status(target) {
			server_connected = server_connected || has_role(&st, "server");
			client_connected = client_connected || has_role(&st, "client");
		}

		// Probe LocalPlayer spawn + position + void check
		let probe_mode = if client_connected { "client" } else { "server" };
		let probe_code = build_player_probe_luau(opts.void_y);
		match exec::run_exec(target, &probe_code, probe_mode, 5000, false, false, false) {
			Ok(res) if res.ok => {
				player_spawned = res.result.get("spawned").and_then(Value::as_bool).unwrap_or(false);
				fell_to_void = res.result.get("fellToVoid").and_then(Value::as_bool).unwrap_or(false);
				if let Some(pos) = res.result.get("playerPos") {
					if !pos.is_null() {
						player_pos = pos.clone();
					}
				}
				player_name = res.result.get("playerName").and_then(Value::as_str).map(str::to_owned);
				humanoid_health = res.result.get("humanoidHealth").and_then(Value::as_f64);
				humanoid_state = res
					.result
					.get("humanoidState")
					.and_then(Value::as_str)
					.map(str::to_owned);
			}
			Ok(res) => {
				probe_error = res
					.error
					.or_else(|| Some(String::from("Player probe returned ok=false")));
			}
			Err(err) => {
				probe_error = Some(err.to_string());
			}
		}

		// Pull live logs from both server and client BEFORE stopping Playtest
		if server_connected {
			let srv_logs = fetch_logs_for_mode(target, "server", 3000);
			push_dedup_logs(
				srv_logs,
				"server",
				&mut seen_logs,
				&mut server_errors,
				&mut client_errors,
				&mut warnings,
			);
		}
		if client_connected {
			let cli_logs = fetch_logs_for_mode(target, "client", 3000);
			push_dedup_logs(
				cli_logs,
				"client",
				&mut seen_logs,
				&mut server_errors,
				&mut client_errors,
				&mut warnings,
			);
		}
	}

	// ALWAYS stop Playtest automatically
	let stopped_cleanly = stop_play_and_wait(target, target_title.as_deref(), stop_timeout_sec);
	if !stopped_cleanly {
		failure_reasons.push(format!(
			"Playtest did not return to Edit mode within {stop_timeout_sec}s after Shift+F5"
		));
	}

	// Wait briefly for Unloading final log flush and merge persisted lastPlaytest logs
	thread::sleep(Duration::from_millis(250));
	let persisted_logs = fetch_logs_for_mode(target, "lastPlaytest", 2000);
	push_dedup_logs(
		persisted_logs,
		"server",
		&mut seen_logs,
		&mut server_errors,
		&mut client_errors,
		&mut warnings,
	);

	if !server_errors.is_empty() {
		failure_reasons.push(format!("{} server runtime error(s)", server_errors.len()));
	}
	if !client_errors.is_empty() {
		failure_reasons.push(format!("{} client runtime error(s)", client_errors.len()));
	}
	if server_connected || client_connected {
		if let Some(ref pe) = probe_error {
			failure_reasons.push(format!("Player probe failed: {pe}"));
		} else {
			if opts.require_player && !player_spawned {
				failure_reasons.push(String::from("LocalPlayer character did not spawn within duration"));
			}
			if fell_to_void {
				failure_reasons.push(format!(
					"LocalPlayer fell into the void (Y < {}): {}",
					opts.void_y, player_pos
				));
			}
		}
	}

	let ok = failure_reasons.is_empty();

	let mut out = serde_json::Map::new();
	out.insert("ok".into(), json!(ok));
	out.insert("durationSec".into(), json!(duration_sec));
	out.insert("bootTimeMs".into(), json!(boot_time_ms));
	out.insert("stoppedCleanly".into(), json!(stopped_cleanly));
	out.insert("serverConnected".into(), json!(server_connected));
	out.insert("clientConnected".into(), json!(client_connected));
	out.insert("playerSpawned".into(), json!(player_spawned));
	out.insert("fellToVoid".into(), json!(fell_to_void));
	out.insert("voidYThreshold".into(), json!(opts.void_y));
	out.insert("playerPos".into(), player_pos);
	if let Some(name) = player_name {
		out.insert("playerName".into(), json!(name));
	}
	if let Some(hp) = humanoid_health {
		out.insert("humanoidHealth".into(), json!(hp));
	}
	if let Some(st) = humanoid_state {
		out.insert("humanoidState".into(), json!(st));
	}
	if let Some(pe) = probe_error {
		out.insert("probeError".into(), json!(pe));
	}
	out.insert("serverErrors".into(), Value::Array(server_errors));
	out.insert("clientErrors".into(), Value::Array(client_errors));
	out.insert("warnings".into(), Value::Array(warnings));
	if !failure_reasons.is_empty() {
		out.insert("failureReasons".into(), json!(failure_reasons));
	}

	Ok(Value::Object(out))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn deduplicates_and_separates_server_client_logs() {
		let mut seen = HashSet::new();
		let mut srv_err = Vec::new();
		let mut cli_err = Vec::new();
		let mut warns = Vec::new();

		let batch = vec![
			json!({ "role": "server", "level": "error", "msg": "nil index", "stack": "Main:12" }),
			json!({ "role": "server", "level": "error", "msg": "nil index", "stack": "Main:12" }),
			json!({ "role": "client", "level": "error", "msg": "UI missing", "stack": "HUD:44" }),
			json!({ "role": "client", "level": "warn", "msg": "slow load" }),
		];

		push_dedup_logs(batch, "server", &mut seen, &mut srv_err, &mut cli_err, &mut warns);
		assert_eq!(srv_err.len(), 1);
		assert_eq!(cli_err.len(), 1);
		assert_eq!(warns.len(), 1);
	}
}
