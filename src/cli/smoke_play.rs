use anyhow::Result;
use clap::Parser;
use serde_json::{json, Value};
use std::{
	collections::HashSet,
	path::PathBuf,
	thread,
	time::{Duration, Instant, SystemTime, UNIX_EPOCH},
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
	#[arg(long, default_value_t = 30)]
	boot_timeout: u64,

	/// Maximum seconds to wait for Studio to return to Edit mode after stopping Play
	#[arg(long, default_value_t = 8)]
	stop_timeout: u64,

	/// Do not fail if LocalPlayer character did not spawn
	#[arg(long)]
	no_require_player: bool,

	/// Optional Luau file or inline script to execute on Client during Playtest
	#[arg(long = "client-probe")]
	client_probe: Option<String>,

	/// Optional Luau file or inline script to execute on Server during Playtest
	#[arg(long = "server-probe")]
	server_probe: Option<String>,

	/// Run client UI audit (TextFits=false, AbsolutePosition/Size overlaps, ScreenOrientation=Sensor)
	#[arg(long = "check-ui")]
	check_ui: bool,

	/// Optional Core Loop trigger action (Luau file or inline code, e.g. button click / attack remote)
	#[arg(long = "trigger")]
	trigger: Option<String>,

	/// Context where `--trigger` runs (`client` or `server`)
	#[arg(long = "trigger-mode", default_value = "client")]
	trigger_mode: String,

	/// Seconds to wait after `--trigger` before collecting probes and logs
	#[arg(long = "trigger-wait", default_value_t = 0.5)]
	trigger_wait: f64,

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
	pub client_probe: Option<String>,
	pub server_probe: Option<String>,
	pub check_ui: bool,
	pub trigger: Option<String>,
	pub trigger_mode: String,
	pub trigger_wait_sec: f64,
}

impl Default for SmokePlayOptions {
	fn default() -> Self {
		Self {
			duration_sec: 3.0,
			void_y: -50.0,
			boot_timeout_sec: 30,
			stop_timeout_sec: 8,
			require_player: true,
			client_probe: None,
			server_probe: None,
			check_ui: false,
			trigger: None,
			trigger_mode: String::from("client"),
			trigger_wait_sec: 0.5,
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
			client_probe: self.client_probe,
			server_probe: self.server_probe,
			check_ui: self.check_ui,
			trigger: self.trigger,
			trigger_mode: self.trigger_mode,
			trigger_wait_sec: self.trigger_wait,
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
		let asset_errs = value["assetErrors"].as_array().map_or(0, Vec::len);
		let warns = value["warnings"].as_array().map_or(0, Vec::len);
		let spawned = value["playerSpawned"].as_bool().unwrap_or(false);

		if ok {
			argon_info!(
				"Smoke playtest PASSED (serverErrors={}, clientErrors={}, assetErrors={}, warnings={}, playerSpawned={}, playerPos={})",
				server_errs,
				client_errs,
				asset_errs,
				warns,
				spawned,
				value["playerPos"]
			);
		} else {
			argon_error!(
				"Smoke playtest FAILED (serverErrors={}, clientErrors={}, assetErrors={}, warnings={}, playerSpawned={}, reasons={})",
				server_errs,
				client_errs,
				asset_errs,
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

fn focus_target_studio(candidates: &[String], action_label: &str) -> Result<String> {
	let studio_count = studio::count_windows().unwrap_or(1);

	#[cfg(any(target_os = "windows", target_os = "macos"))]
	{
		if !studio::is_running(None)? {
			anyhow::bail!("Roblox Studio window not found");
		}
		let matched_title = if !candidates.is_empty() {
			match studio::focus_candidates(candidates) {
				Ok(title) => title,
				Err(err) => {
					if studio_count > 1 {
						anyhow::bail!(
							"Refused to send {action_label} with {studio_count} Studio windows open because target window ({:?}) could not be uniquely focused ({err})",
							candidates
						);
					}
					studio::focus_candidates(&[])?
				}
			}
		} else if studio_count > 1 {
			anyhow::bail!("Refused to send blind {action_label} while {studio_count} Roblox Studio windows are open");
		} else {
			studio::focus_candidates(&[])?
		};
		thread::sleep(Duration::from_millis(120));
		Ok(matched_title)
	}

	#[cfg(target_os = "linux")]
	{
		let _ = (candidates, action_label, studio_count);
		anyhow::bail!("Smoke playtest Studio shortcuts are not supported on Linux")
	}
}

fn send_play_shortcut(candidates: &[String]) -> Result<String> {
	let matched = focus_target_studio(candidates, "F5 (Play)")?;

	#[cfg(target_os = "windows")]
	{
		let mut kb = KeyBondingInstance::new().map_err(|e| anyhow::anyhow!("{e:?}"))?;
		kb.add_key(KeyboardKey::KeyF5);
		kb.launching();
		Ok(matched)
	}

	#[cfg(target_os = "macos")]
	{
		Command::new("osascript")
			.args(["-e", r#"tell application "System Events" to key code 96"#])
			.output()?;
		Ok(matched)
	}

	#[cfg(target_os = "linux")]
	{
		let _ = matched;
		anyhow::bail!("Smoke playtest is not supported on Linux")
	}
}

fn send_stop_shortcut(candidates: &[String]) -> Result<()> {
	focus_target_studio(candidates, "Shift+F5 (Stop)")?;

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

fn fetch_logs_for_mode(
	target: &client_util::TargetSession,
	mode: &str,
	timeout_ms: u64,
	since_ts: Option<u64>,
	include_history: bool,
) -> Vec<Value> {
	let client = client_util::shared_client();
	let mut payload = json!({
		"level": "warn",
		"limit": 200,
		"clear": false,
		"mode": mode,
		"includeHistory": include_history,
		"timeoutMs": timeout_ms,
	});
	if let Some(ts) = since_ts {
		payload["sinceTs"] = json!(ts);
	}
	let resp = match client_util::with_headers_timeout(
		client.post(format!("{}/logs", target.address)).json(&payload),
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

#[allow(clippy::too_many_arguments)]
fn run_native_smoke_probe(
	target: &client_util::TargetSession,
	mode: &str,
	void_y: f64,
	check_ui: bool,
	wait_character_sec: f64,
	collect_logs: bool,
	since_ts: Option<u64>,
	timeout_ms: u64,
) -> Result<Value> {
	let client = client_util::shared_client();
	let mut payload = json!({
		"mode": mode,
		"voidY": void_y,
		"checkUi": check_ui,
		"waitCharacterSec": wait_character_sec,
		"collectLogs": collect_logs,
		"timeoutMs": timeout_ms,
	});
	if let Some(ts) = since_ts {
		payload["sinceTs"] = json!(ts);
	}
	let resp = client_util::with_headers_timeout(
		client.post(format!("{}/smoke-probe", target.address)).json(&payload),
		target,
		timeout_ms + 3000,
	)
	.send()?;
	let status = resp.status();
	let val: Value = resp.json()?;
	if !status.is_success() && val.get("ok").and_then(Value::as_bool) != Some(false) {
		anyhow::bail!("Native smoke probe HTTP {status}");
	}
	Ok(val)
}

pub(crate) fn is_engine_asset_error_msg(msg: &str) -> bool {
	let low = msg.to_ascii_lowercase();
	if low.contains("unable to generate surfaceappearance")
		|| low.contains("asset type does not match requested type")
		|| low.contains("invalid contentid")
		|| low.contains("invalid content")
	{
		return true;
	}
	if low.contains("surfaceappearance")
		&& (low.contains("unable")
			|| low.contains("failed")
			|| low.contains("error")
			|| low.contains("invalid")
			|| low.contains("not match"))
	{
		return true;
	}
	if low.contains("contentid")
		&& (low.contains("invalid")
			|| low.contains("failed")
			|| low.contains("unable")
			|| low.contains("error")
			|| low.contains("not match")
			|| low.contains("mismatch")
			|| low.contains("denied")
			|| low.contains("403")
			|| low.contains("404"))
	{
		return true;
	}
	if (low.contains("failed to load") || low.contains("unable to download") || low.contains("could not fetch"))
		&& (low.contains("rbxassetid")
			|| low.contains("content")
			|| low.contains("surfaceappearance")
			|| low.contains("texture")
			|| low.contains("image")
			|| low.contains("decal")
			|| low.contains("mesh")
			|| low.contains("sound")
			|| low.contains("animation"))
	{
		return true;
	}
	false
}

#[cfg(test)]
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

fn resolve_luau_input(raw: &str) -> Result<String> {
	let trimmed = raw.trim();
	if trimmed.is_empty() {
		anyhow::bail!("Empty Luau probe/trigger input");
	}
	if !trimmed.contains('\n') {
		let p = std::path::Path::new(trimmed);
		if p.is_file() {
			return Ok(std::fs::read_to_string(p)?);
		}
	}
	Ok(raw.to_owned())
}

#[cfg(test)]
fn build_ui_check_luau() -> &'static str {
	r#"
local Players = game:GetService("Players")
local StarterGui = game:GetService("StarterGui")
local lp = Players.LocalPlayer
local playerGui = lp and lp:FindFirstChildOfClass("PlayerGui")

local issues = {}
local textOverflowCount = 0
local overlapCount = 0
local maxIssues = 60

local function pushIssue(entry)
	if #issues < maxIssues then
		table.insert(issues, entry)
	end
end

local starterOri = tostring(StarterGui.ScreenOrientation)
local playerOri = playerGui and tostring(playerGui.ScreenOrientation) or starterOri
local sensorOrientation = (StarterGui.ScreenOrientation == Enum.ScreenOrientation.Sensor)
	or (playerGui ~= nil and playerGui.ScreenOrientation == Enum.ScreenOrientation.Sensor)

if sensorOrientation then
	pushIssue({
		kind = "sensorOrientation",
		severity = "error",
		path = playerGui and playerGui:GetFullName() or "StarterGui",
		detail = "ScreenOrientation is Sensor (rotates unpredictably on mobile; lock LandscapeSensor or Portrait)",
	})
end

local function isEffectivelyVisible(gui)
	local cur = gui
	while cur do
		if cur:IsA("LayerCollector") then
			if not cur.Enabled then
				return false
			end
			return true
		elseif cur:IsA("GuiObject") then
			if not cur.Visible then
				return false
			end
		end
		cur = cur.Parent
	end
	return false
end

local function isVisualLeaf(obj)
	if obj:IsA("TextLabel") or obj:IsA("TextButton") or obj:IsA("TextBox") then
		return obj.Text ~= "" and obj.TextTransparency < 0.95
	end
	if obj:IsA("ImageButton") then
		return obj.ImageTransparency < 0.95 or obj.BackgroundTransparency < 0.95
	end
	return false
end

local function isAncestorOrDescendant(a, b)
	return a:IsDescendantOf(b) or b:IsDescendantOf(a)
end

if playerGui then
	for _, gui in ipairs(playerGui:GetChildren()) do
		if gui:IsA("ScreenGui") and gui.Enabled then
			local boxes = {}
			for _, desc in ipairs(gui:GetDescendants()) do
				if desc:IsA("GuiObject") and isEffectivelyVisible(desc) then
					local sz = desc.AbsoluteSize
					local pos = desc.AbsolutePosition
					if sz.X >= 2 and sz.Y >= 2 then
						if (desc:IsA("TextLabel") or desc:IsA("TextButton") or desc:IsA("TextBox"))
							and desc.Text ~= ""
							and desc.TextTransparency < 0.95
						then
							local fits = desc.TextFits
							if not fits then
								textOverflowCount += 1
								local tb = desc.TextBounds
								pushIssue({
									kind = "textOverflow",
									severity = "error",
									path = desc:GetFullName(),
									text = string.sub(desc.Text, 1, 60),
									size = { x = math.floor(sz.X + 0.5), y = math.floor(sz.Y + 0.5) },
									textBounds = { x = math.floor(tb.X + 0.5), y = math.floor(tb.Y + 0.5) },
								})
							end
						end

						if isVisualLeaf(desc) then
							table.insert(boxes, {
								inst = desc,
								x1 = pos.X,
								y1 = pos.Y,
								x2 = pos.X + sz.X,
								y2 = pos.Y + sz.Y,
								area = sz.X * sz.Y,
							})
						end
					end
				end
			end

			for i = 1, #boxes do
				local a = boxes[i]
				for j = i + 1, #boxes do
					local b = boxes[j]
					if not isAncestorOrDescendant(a.inst, b.inst) then
						local ix = math.min(a.x2, b.x2) - math.max(a.x1, b.x1)
						local iy = math.min(a.y2, b.y2) - math.max(a.y1, b.y1)
						if ix > 4 and iy > 4 then
							local interArea = ix * iy
							local minArea = math.min(a.area, b.area)
							if minArea > 0 and (interArea / minArea) >= 0.15 then
								overlapCount += 1
								pushIssue({
									kind = "overlap",
									severity = "error",
									a = a.inst:GetFullName(),
									b = b.inst:GetFullName(),
									overlapPx = { w = math.floor(ix + 0.5), h = math.floor(iy + 0.5) },
								})
							end
						end
					end
				end
			end
		end
	end
end

return {
	ok = (not sensorOrientation) and textOverflowCount == 0 and overlapCount == 0,
	screenOrientation = playerOri,
	starterOrientation = starterOri,
	sensorOrientation = sensorOrientation,
	textOverflowCount = textOverflowCount,
	overlapCount = overlapCount,
	issueCount = textOverflowCount + overlapCount + (sensorOrientation and 1 or 0),
	issues = issues,
}
"#
}

#[allow(clippy::too_many_arguments)]
fn push_dedup_logs(
	entries: Vec<Value>,
	default_role: &str,
	seen: &mut HashSet<(String, String, String)>,
	seen_asset_msgs: &mut HashSet<String>,
	server_errors: &mut Vec<Value>,
	client_errors: &mut Vec<Value>,
	asset_errors: &mut Vec<Value>,
	warnings: &mut Vec<Value>,
) {
	for mut entry in entries {
		let mut level = entry
			.get("level")
			.and_then(Value::as_str)
			.unwrap_or("warn")
			.to_ascii_lowercase();
		let msg = entry.get("msg").and_then(Value::as_str).unwrap_or("").to_owned();
		if msg.is_empty() {
			continue;
		}
		let is_asset_err =
			entry.get("assetError").and_then(Value::as_bool).unwrap_or(false) || is_engine_asset_error_msg(&msg);
		if is_asset_err && level != "error" {
			level = String::from("error");
			if let Some(obj) = entry.as_object_mut() {
				obj.insert("level".into(), Value::String(String::from("error")));
				obj.insert("assetError".into(), Value::Bool(true));
			}
		}

		let role = entry
			.get("role")
			.and_then(Value::as_str)
			.filter(|s| !s.is_empty())
			.unwrap_or(default_role)
			.to_ascii_lowercase();

		if let Some(obj) = entry.as_object_mut() {
			obj.entry("role".to_owned())
				.or_insert_with(|| Value::String(role.clone()));
		}

		if is_asset_err && seen_asset_msgs.insert(msg.clone()) {
			asset_errors.push(entry.clone());
		}

		let key = (role.clone(), level.clone(), msg);
		if !seen.insert(key) {
			continue;
		}

		if level == "error" {
			if role == "client" {
				client_errors.push(entry);
			} else if role == "server" || !is_asset_err {
				server_errors.push(entry);
			}
		} else if level == "warn" {
			warnings.push(entry);
		}
	}
}

fn stop_play_and_wait(target: &client_util::TargetSession, candidates: &[String], stop_timeout_sec: u64) -> bool {
	let _ = send_stop_shortcut(candidates);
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
			let _ = send_stop_shortcut(candidates);
		}
	}

	false
}

pub fn run_smoke_play(target: &client_util::TargetSession, opts: &SmokePlayOptions) -> Result<Value> {
	let duration_sec = opts.duration_sec.clamp(0.5, 30.0);
	let boot_timeout_sec = opts.boot_timeout_sec.clamp(3, 120);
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
				"assetErrors": [],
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
			"assetErrors": [],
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
			"assetErrors": [],
			"warnings": [],
			"playerPos": null,
		}));
	}

	let mut target_candidates: Vec<String> = Vec::new();
	let mut push_cand = |s: &str| {
		let t = s.trim();
		if !t.is_empty()
			&& !target_candidates
				.iter()
				.any(|existing| existing.eq_ignore_ascii_case(t))
		{
			target_candidates.push(t.to_owned());
		}
	};
	if let Some(edit_name) = initial_status
		.client_roles
		.iter()
		.find(|c| c.role.eq_ignore_ascii_case("edit"))
		.map(|c| c.name.as_str())
	{
		push_cand(edit_name);
	}
	if let Some(ref active) = initial_status.active_project {
		push_cand(active);
	}
	if !initial_status.project_name.is_empty() {
		push_cand(&initial_status.project_name);
	}
	if let Some(first) = initial_status.clients.first() {
		push_cand(first);
	}

	clear_daemon_playtest_logs(target);
	let playtest_start_ts = SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.unwrap_or_default()
		.as_secs()
		.saturating_sub(1);

	// Notify the daemon which route is about to enter Playtest so multi-Studio workspaces
	// never misroute a Playtest bridge that reports placeId=0 or generic `Game`.
	let _ = client_util::with_headers_timeout(
		client_util::shared_client().post(format!("{}/playtest/expect", target.address)),
		target,
		2_000,
	)
	.send();

	let started_at = Instant::now();
	let focused_window = match send_play_shortcut(&target_candidates) {
		Ok(title) => title,
		Err(err) => {
			return Ok(json!({
				"ok": false,
				"errorCode": "PLAY_START_FAILED",
				"error": err.to_string(),
				"serverErrors": [],
				"clientErrors": [],
				"assetErrors": [],
				"warnings": [],
				"playerPos": null,
			}));
		}
	};

	// Wait for the Playtest Server bridge (~2-4s), then allow a brief grace (up to 4s)
	// for its replicated Client relay (RemoteEvent/RemoteFunction + RunContext=Client Script)
	// to signal ready. Never burn 30s waiting for a direct Client HTTP bridge since Roblox
	// blocks HttpService inside the Play Solo Client DataModel.
	let boot_deadline = Instant::now() + Duration::from_secs(boot_timeout_sec);
	let relay_grace = Duration::from_secs(4);

	let mut server_connected = false;
	let mut client_connected = false;
	let mut client_relay = false;
	let mut server_connected_at: Option<Instant> = None;
	let mut client_connected_at: Option<Instant> = None;

	loop {
		let now = Instant::now();
		let effective_deadline = if let Some(srv_t) = server_connected_at {
			(srv_t + relay_grace).min(boot_deadline)
		} else {
			boot_deadline
		};
		if now >= effective_deadline {
			break;
		}

		thread::sleep(Duration::from_millis(120));
		if let Some(st) = client_util::fetch_daemon_status(target) {
			let srv = has_role(&st, "server");
			let direct_cli = has_role(&st, "client");
			let relay_cli = st.client_relay_ready;
			if srv && !server_connected {
				server_connected = true;
				server_connected_at = Some(Instant::now());
			}
			if (direct_cli || relay_cli) && !client_connected {
				client_connected = true;
				client_relay = client_relay || relay_cli;
				client_connected_at = Some(Instant::now());
			}
			if server_connected && client_connected {
				break;
			}
		}
	}
	let boot_time_ms = started_at.elapsed().as_millis() as u64;
	let client_wait_ms = match (server_connected_at, client_connected_at) {
		(Some(f), Some(c)) if c >= f => Some(c.duration_since(f).as_millis() as u64),
		_ => None,
	};

	let mut failure_reasons: Vec<String> = Vec::new();
	let mut server_errors: Vec<Value> = Vec::new();
	let mut client_errors: Vec<Value> = Vec::new();
	let mut asset_errors: Vec<Value> = Vec::new();
	let mut warnings: Vec<Value> = Vec::new();
	let mut seen_logs: HashSet<(String, String, String)> = HashSet::new();
	let mut seen_asset_msgs: HashSet<String> = HashSet::new();

	let mut player_spawned = false;
	let mut fell_to_void = false;
	let mut player_pos: Value = Value::Null;
	let mut player_name: Option<String> = None;
	let mut humanoid_health: Option<f64> = None;
	let mut humanoid_state: Option<String> = None;
	let mut probe_error: Option<String> = None;
	let mut probe_native = false;
	let mut trigger_result: Option<Value> = None;
	let mut ui_check_result: Option<Value> = None;
	let mut client_probe_result: Option<Value> = None;
	let mut server_probe_result: Option<Value> = None;

	if !server_connected && !client_connected {
		let mut detail = format!(
			"Timed out after {boot_timeout_sec}s waiting for Playtest server plugin bridge to connect (focused window: '{focused_window}')"
		);
		if let Some(st) = client_util::fetch_daemon_status(target) {
			if let Some(other) = st
				.workspace_clients
				.iter()
				.find(|wc| wc.client_roles.iter().any(|r| r.role.eq_ignore_ascii_case("server")))
			{
				detail.push_str(&format!(
					"; note: Playtest server bridge connected on route '{}' (placeId={:?}) instead of target project '{}'",
					other.project, other.place_id, st.project_name
				));
			}
		}
		failure_reasons.push(detail);
	} else {
		// Let the game run for `duration_sec`
		thread::sleep(Duration::from_secs_f64(duration_sec));

		// Re-check currently live roles right before probing
		let mut server_live = false;
		let mut client_direct_live = false;
		for attempt in 0..10 {
			if let Some(st) = client_util::fetch_daemon_status(target) {
				server_live = has_role(&st, "server");
				client_direct_live = has_role(&st, "client");
				if st.client_relay_ready {
					client_relay = true;
					client_connected = true;
				}
				server_connected = server_connected || server_live;
				client_connected = client_connected || client_direct_live;
				if server_live || client_direct_live {
					break;
				}
			}
			if attempt < 9 {
				thread::sleep(Duration::from_millis(200));
			}
		}

		// Native plugin probe (zero loadstring): runs on Server (which invokes the replicated
		// Client relay via RemoteFunction for uiCheck + Client LogService) or direct Client.
		let probe_mode = if client_direct_live { "client" } else { "server" };
		let combined_ui_in_first_probe = opts.check_ui && opts.trigger.is_none();

		let mut probe_outcome = run_native_smoke_probe(
			target,
			probe_mode,
			opts.void_y,
			combined_ui_in_first_probe,
			3.0,
			true,
			Some(playtest_start_ts),
			18_000,
		);
		let mut actual_probe_mode = probe_mode;

		let primary_ok = matches!(&probe_outcome, Ok(v) if v.get("ok").and_then(Value::as_bool) == Some(true));
		if !primary_ok {
			let alt_mode = if probe_mode == "client" && server_live {
				Some("server")
			} else if probe_mode == "server" && client_direct_live {
				Some("client")
			} else {
				None
			};
			if let Some(alt) = alt_mode {
				let alt_res = run_native_smoke_probe(
					target,
					alt,
					opts.void_y,
					combined_ui_in_first_probe,
					3.0,
					true,
					Some(playtest_start_ts),
					18_000,
				);
				if matches!(&alt_res, Ok(v) if v.get("ok").and_then(Value::as_bool) == Some(true)) {
					probe_outcome = alt_res;
					actual_probe_mode = alt;
				}
			}
		}

		match probe_outcome {
			Ok(res) if res.get("ok").and_then(Value::as_bool) == Some(true) => {
				probe_native = res.get("native").and_then(Value::as_bool).unwrap_or(true);
				if res.get("clientRelay").and_then(Value::as_bool) == Some(true) {
					client_relay = true;
					client_connected = true;
				}
				player_spawned = res.get("spawned").and_then(Value::as_bool).unwrap_or(false);
				fell_to_void = res.get("fellToVoid").and_then(Value::as_bool).unwrap_or(false);
				if let Some(pos) = res.get("playerPos") {
					if !pos.is_null() {
						player_pos = pos.clone();
					}
				}
				player_name = res.get("playerName").and_then(Value::as_str).map(str::to_owned);
				humanoid_health = res.get("humanoidHealth").and_then(Value::as_f64);
				humanoid_state = res.get("humanoidState").and_then(Value::as_str).map(str::to_owned);

				if let Some(logs) = res.get("logs").and_then(Value::as_array) {
					push_dedup_logs(
						logs.clone(),
						actual_probe_mode,
						&mut seen_logs,
						&mut seen_asset_msgs,
						&mut server_errors,
						&mut client_errors,
						&mut asset_errors,
						&mut warnings,
					);
				}

				if combined_ui_in_first_probe {
					if let Some(ui) = res.get("uiCheck") {
						let ui_ok = ui.get("ok").and_then(Value::as_bool).unwrap_or(true);
						if !ui_ok {
							let to = ui.get("textOverflowCount").and_then(Value::as_u64).unwrap_or(0);
							let ov = ui.get("overlapCount").and_then(Value::as_u64).unwrap_or(0);
							let dg = ui.get("darkGradientCount").and_then(Value::as_u64).unwrap_or(0);
							let si = ui.get("screenInsetsCount").and_then(Value::as_u64).unwrap_or(0);
							let sen = ui.get("sensorOrientation").and_then(Value::as_bool).unwrap_or(false);
							if let Some(ui_err) = ui.get("error").and_then(Value::as_str) {
								failure_reasons.push(format!("UI check failed: {ui_err}"));
							} else {
								failure_reasons.push(format!(
									"UI check failed (textOverflow={to}, overlaps={ov}, darkGradients={dg}, screenInsets={si}, sensorOrientation={sen})"
								));
							}
						}
						ui_check_result = Some(ui.clone());
					}
				}
			}
			Ok(res) => {
				let err_code = res.get("errorCode").and_then(Value::as_str).unwrap_or("");
				let err_msg = res
					.get("error")
					.and_then(Value::as_str)
					.unwrap_or("Native smoke probe returned ok=false");
				if err_code == "SMOKE_PROBE_TIMEOUT" {
					probe_error = Some(format!(
						"{err_msg} (reinstall updated Polaris.rbxm if Studio plugin predates native SmokeProbeRequest)"
					));
				} else {
					probe_error = Some(err_msg.to_owned());
				}
			}
			Err(err) => {
				probe_error = Some(err.to_string());
			}
		}

		// Optional Core Loop trigger action (e.g. click/attack/remote) before post-trigger UI & custom probes
		if let Some(ref raw_trigger) = opts.trigger {
			let trig_mode = match opts.trigger_mode.to_ascii_lowercase().as_str() {
				"server" if server_connected => "server",
				"client" if client_direct_live => "client",
				_ if client_direct_live => "client",
				_ => "server",
			};
			match resolve_luau_input(raw_trigger) {
				Ok(code) => match exec::run_exec(target, &code, trig_mode, 10_000, true, true, false) {
					Ok(res) => {
						if !res.ok {
							failure_reasons.push(format!(
								"Trigger ({trig_mode}) failed: {}",
								res.error.as_deref().unwrap_or("unknown error")
							));
						} else if res.result.as_bool() == Some(false)
							|| res.result.get("ok").and_then(Value::as_bool) == Some(false)
						{
							failure_reasons.push(format!("Trigger ({trig_mode}) returned false/not-ok"));
						}
						trigger_result = Some(serde_json::to_value(res).unwrap_or(Value::Null));
					}
					Err(err) => {
						failure_reasons.push(format!("Trigger ({trig_mode}) error: {err}"));
						trigger_result = Some(json!({ "ok": false, "error": err.to_string() }));
					}
				},
				Err(err) => {
					failure_reasons.push(format!("Trigger load error: {err}"));
					trigger_result = Some(json!({ "ok": false, "error": err.to_string() }));
				}
			}
			let wait_s = opts.trigger_wait_sec.clamp(0.0, 10.0);
			if wait_s > 0.0 {
				thread::sleep(Duration::from_secs_f64(wait_s));
			}
		}

		// Native UI audit via Client relay on Server (when not already collected in first probe, e.g. after trigger)
		if opts.check_ui && ui_check_result.is_none() {
			if client_connected || server_connected {
				let ui_mode = if client_direct_live { "client" } else { "server" };
				match run_native_smoke_probe(
					target,
					ui_mode,
					opts.void_y,
					true,
					0.5,
					false,
					Some(playtest_start_ts),
					15_000,
				) {
					Ok(res) if res.get("ok").and_then(Value::as_bool) == Some(true) => {
						if res.get("clientRelay").and_then(Value::as_bool) == Some(true) {
							client_relay = true;
							client_connected = true;
						}
						let ui = res.get("uiCheck").cloned().unwrap_or_else(|| json!({ "ok": true }));
						let ui_ok = ui.get("ok").and_then(Value::as_bool).unwrap_or(true);
						if !ui_ok {
							let to = ui.get("textOverflowCount").and_then(Value::as_u64).unwrap_or(0);
							let ov = ui.get("overlapCount").and_then(Value::as_u64).unwrap_or(0);
							let dg = ui.get("darkGradientCount").and_then(Value::as_u64).unwrap_or(0);
							let si = ui.get("screenInsetsCount").and_then(Value::as_u64).unwrap_or(0);
							let sen = ui.get("sensorOrientation").and_then(Value::as_bool).unwrap_or(false);
							if let Some(ui_err) = ui.get("error").and_then(Value::as_str) {
								failure_reasons.push(format!("UI check failed: {ui_err}"));
							} else {
								failure_reasons.push(format!(
									"UI check failed (textOverflow={to}, overlaps={ov}, darkGradients={dg}, screenInsets={si}, sensorOrientation={sen})"
								));
							}
						}
						ui_check_result = Some(ui);
					}
					Ok(res) => {
						let err = res
							.get("error")
							.and_then(Value::as_str)
							.unwrap_or("Native UI check failed")
							.to_owned();
						failure_reasons.push(format!("UI check execution failed: {err}"));
						ui_check_result = Some(json!({ "ok": false, "error": err }));
					}
					Err(err) => {
						failure_reasons.push(format!("UI check error: {err}"));
						ui_check_result = Some(json!({ "ok": false, "error": err.to_string() }));
					}
				}
			} else {
				failure_reasons.push(String::from(
					"UI check requested but Client Playtest bridge did not connect",
				));
				ui_check_result = Some(json!({
					"ok": false,
					"error": "Client Playtest bridge not connected",
				}));
			}
		}

		// Optional custom client probe
		if let Some(ref raw_cp) = opts.client_probe {
			if client_connected {
				match resolve_luau_input(raw_cp) {
					Ok(code) => match exec::run_exec(target, &code, "client", 10_000, true, true, false) {
						Ok(res) => {
							if !res.ok {
								failure_reasons.push(format!(
									"Client probe failed: {}",
									res.error.as_deref().unwrap_or("unknown error")
								));
							} else if res.result.as_bool() == Some(false)
								|| res.result.get("ok").and_then(Value::as_bool) == Some(false)
							{
								failure_reasons.push(String::from("Client probe returned ok=false"));
							}
							client_probe_result = Some(serde_json::to_value(res).unwrap_or(Value::Null));
						}
						Err(err) => {
							failure_reasons.push(format!("Client probe error: {err}"));
							client_probe_result = Some(json!({ "ok": false, "error": err.to_string() }));
						}
					},
					Err(err) => {
						failure_reasons.push(format!("Client probe load error: {err}"));
						client_probe_result = Some(json!({ "ok": false, "error": err.to_string() }));
					}
				}
			} else {
				failure_reasons.push(String::from("Client probe requested but Client bridge did not connect"));
				client_probe_result = Some(json!({ "ok": false, "error": "Client bridge not connected" }));
			}
		}

		// Optional custom server probe
		if let Some(ref raw_sp) = opts.server_probe {
			if server_connected {
				match resolve_luau_input(raw_sp) {
					Ok(code) => match exec::run_exec(target, &code, "server", 10_000, true, true, false) {
						Ok(res) => {
							if !res.ok {
								failure_reasons.push(format!(
									"Server probe failed: {}",
									res.error.as_deref().unwrap_or("unknown error")
								));
							} else if res.result.as_bool() == Some(false)
								|| res.result.get("ok").and_then(Value::as_bool) == Some(false)
							{
								failure_reasons.push(String::from("Server probe returned ok=false"));
							}
							server_probe_result = Some(serde_json::to_value(res).unwrap_or(Value::Null));
						}
						Err(err) => {
							failure_reasons.push(format!("Server probe error: {err}"));
							server_probe_result = Some(json!({ "ok": false, "error": err.to_string() }));
						}
					},
					Err(err) => {
						failure_reasons.push(format!("Server probe load error: {err}"));
						server_probe_result = Some(json!({ "ok": false, "error": err.to_string() }));
					}
				}
			} else {
				failure_reasons.push(String::from("Server probe requested but Server bridge did not connect"));
				server_probe_result = Some(json!({ "ok": false, "error": "Server bridge not connected" }));
			}
		}

		// Pull live logs (including LogService:GetLogHistory engine/asset errors) BEFORE stopping Playtest
		if server_connected {
			let srv_logs = fetch_logs_for_mode(target, "server", 3000, Some(playtest_start_ts), true);
			push_dedup_logs(
				srv_logs,
				"server",
				&mut seen_logs,
				&mut seen_asset_msgs,
				&mut server_errors,
				&mut client_errors,
				&mut asset_errors,
				&mut warnings,
			);
		}
		if client_direct_live {
			let cli_logs = fetch_logs_for_mode(target, "client", 3000, Some(playtest_start_ts), true);
			push_dedup_logs(
				cli_logs,
				"client",
				&mut seen_logs,
				&mut seen_asset_msgs,
				&mut server_errors,
				&mut client_errors,
				&mut asset_errors,
				&mut warnings,
			);
		}
	}

	// ALWAYS stop Playtest automatically
	let stopped_cleanly = stop_play_and_wait(target, &target_candidates, stop_timeout_sec);
	if !stopped_cleanly {
		failure_reasons.push(format!(
			"Playtest did not return to Edit mode within {stop_timeout_sec}s after Shift+F5"
		));
	}

	// Wait briefly for Unloading final log flush and merge persisted lastPlaytest logs
	thread::sleep(Duration::from_millis(250));
	let persisted_logs = fetch_logs_for_mode(target, "lastPlaytest", 2000, None, false);
	push_dedup_logs(
		persisted_logs,
		"server",
		&mut seen_logs,
		&mut seen_asset_msgs,
		&mut server_errors,
		&mut client_errors,
		&mut asset_errors,
		&mut warnings,
	);

	// Also inspect main Studio Edit LogService history since Playtest start to catch C++ rendering/asset
	// errors (e.g. `Unable to generate SurfaceAppearance`, `Asset type does not match requested type`,
	// `Invalid ContentId`) that Roblox sometimes emits only to the host Studio Output.
	let edit_engine_logs = fetch_logs_for_mode(target, "edit", 2500, Some(playtest_start_ts), true);
	let engine_only: Vec<Value> = edit_engine_logs
		.into_iter()
		.filter(|entry| {
			let msg = entry.get("msg").and_then(Value::as_str).unwrap_or("");
			entry.get("assetError").and_then(Value::as_bool).unwrap_or(false) || is_engine_asset_error_msg(msg)
		})
		.collect();
	push_dedup_logs(
		engine_only,
		"engine",
		&mut seen_logs,
		&mut seen_asset_msgs,
		&mut server_errors,
		&mut client_errors,
		&mut asset_errors,
		&mut warnings,
	);

	if !server_errors.is_empty() {
		failure_reasons.push(format!("{} server runtime error(s)", server_errors.len()));
	}
	if !client_errors.is_empty() {
		failure_reasons.push(format!("{} client runtime error(s)", client_errors.len()));
	}
	if !asset_errors.is_empty() {
		failure_reasons.push(format!(
			"{} engine/asset error(s) (SurfaceAppearance/ContentId/AssetType)",
			asset_errors.len()
		));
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
	out.insert("nativeProbe".into(), json!(probe_native));
	out.insert("durationSec".into(), json!(duration_sec));
	out.insert("bootTimeMs".into(), json!(boot_time_ms));
	if let Some(cw) = client_wait_ms {
		out.insert("clientWaitMs".into(), json!(cw));
	}
	out.insert("stoppedCleanly".into(), json!(stopped_cleanly));
	out.insert("serverConnected".into(), json!(server_connected));
	out.insert("clientConnected".into(), json!(client_connected));
	out.insert("clientRelay".into(), json!(client_relay));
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
	if let Some(tr) = trigger_result {
		out.insert("triggerResult".into(), tr);
	}
	if let Some(ui) = ui_check_result {
		out.insert("uiCheck".into(), ui);
	}
	if let Some(cp) = client_probe_result {
		out.insert("clientProbe".into(), cp);
	}
	if let Some(sp) = server_probe_result {
		out.insert("serverProbe".into(), sp);
	}
	out.insert("serverErrors".into(), Value::Array(server_errors));
	out.insert("clientErrors".into(), Value::Array(client_errors));
	out.insert("assetErrors".into(), Value::Array(asset_errors));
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
	fn deduplicates_and_separates_server_client_and_asset_logs() {
		let mut seen = HashSet::new();
		let mut seen_assets = HashSet::new();
		let mut srv_err = Vec::new();
		let mut cli_err = Vec::new();
		let mut asset_err = Vec::new();
		let mut warns = Vec::new();

		let batch = vec![
			json!({ "role": "server", "level": "error", "msg": "nil index", "stack": "Main:12" }),
			json!({ "role": "server", "level": "error", "msg": "nil index", "stack": "Main:12" }),
			json!({ "role": "client", "level": "error", "msg": "UI missing", "stack": "HUD:44" }),
			json!({ "role": "client", "level": "warn", "msg": "slow load" }),
			json!({ "role": "engine", "level": "output", "msg": "Unable to generate SurfaceAppearance for ChairTemplate: Asset type does not match requested type" }),
			json!({ "role": "client", "level": "error", "msg": "Unable to generate SurfaceAppearance for ChairTemplate: Asset type does not match requested type" }),
		];

		push_dedup_logs(
			batch,
			"server",
			&mut seen,
			&mut seen_assets,
			&mut srv_err,
			&mut cli_err,
			&mut asset_err,
			&mut warns,
		);
		assert_eq!(srv_err.len(), 1);
		assert_eq!(cli_err.len(), 2);
		assert_eq!(asset_err.len(), 1);
		assert_eq!(warns.len(), 1);
	}

	#[test]
	fn detects_surface_appearance_and_content_id_engine_errors() {
		assert!(is_engine_asset_error_msg(
			"Unable to generate SurfaceAppearance for Workspace.ChairTemplate.SurfaceAppearance"
		));
		assert!(is_engine_asset_error_msg("Asset type does not match requested type"));
		assert!(is_engine_asset_error_msg(
			"Invalid ContentId rbxassetid://999999 on SurfaceAppearance.ColorMap"
		));
		assert!(!is_engine_asset_error_msg("Player spawned cleanly at (0, 5, 0)"));
	}

	#[test]
	fn ui_check_luau_has_valid_syntax() {
		let issues = crate::luau_check::validate_luau(build_ui_check_luau(), Some("ui_check.luau"));
		assert!(issues.is_empty(), "UI check Luau syntax issues: {issues:?}");
		let p_issues = crate::luau_check::validate_luau(&build_player_probe_luau(-50.0), Some("player_probe.luau"));
		assert!(p_issues.is_empty(), "Player probe Luau syntax issues: {p_issues:?}");
	}
}
