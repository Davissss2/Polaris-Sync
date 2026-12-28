use anyhow::{bail, Context, Result};
use clap::Parser;
use colored::Colorize;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::{
	collections::{BTreeMap, BTreeSet},
	fs,
	path::{Path, PathBuf},
};
use uuid::Uuid;

use crate::{
	argon_info,
	cli::{client_util, exec, Cli},
	ext::PathExt,
	sessions, util,
};

const STANDARD_SERVICES: &[&str] = &[
	"ReplicatedFirst",
	"ReplicatedStorage",
	"ServerScriptService",
	"ServerStorage",
	"StarterGui",
	"StarterPack",
	"StarterPlayer",
];

const EXTRA_SCRIPT_SERVICES: &[&str] = &["Workspace", "Lighting", "SoundService"];

/// Bootstrap a local Polaris project from a live Roblox Studio place (default.project.json + polaris.toml + atomic script pull)
#[derive(Parser)]
pub struct Bootstrap {
	/// Target game directory to create or populate (e.g. `games/CafeRush`)
	#[arg()]
	dir: PathBuf,

	/// Pull placeId, gameId, and all Luau scripts directly from the connected Roblox Studio place
	#[arg(long = "from-studio")]
	from_studio: bool,

	/// Override project name (defaults to directory name or Studio place name)
	#[arg(short = 'n', long)]
	name: Option<String>,

	/// Overwrite existing `default.project.json` / `polaris.toml` if present
	#[arg(short = 'f', long)]
	force: bool,

	/// Create `default.project.json` + `polaris.toml` + `src/` without pulling scripts from Studio
	#[arg(long = "no-pull")]
	no_pull: bool,

	/// Timeout in seconds waiting for Studio script extraction (default: 90, max: 300)
	#[arg(short = 't', long, default_value_t = 90)]
	timeout: u64,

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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractedScript {
	pub service: String,
	pub segments: Vec<String>,
	pub class_name: String,
	#[serde(default)]
	pub source: String,
	#[serde(default)]
	pub has_child_scripts: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StudioBootstrapPayload {
	#[serde(default)]
	place_id: u64,
	#[serde(default)]
	game_id: u64,
	#[serde(default)]
	place_name: String,
	#[serde(default)]
	scripts: Vec<ExtractedScript>,
}

impl Bootstrap {
	pub fn main(self) -> Result<()> {
		let _ = self.from_studio;
		let target = client_util::resolve_target(None, self.session, self.host, self.port)?;
		let timeout_ms = exec::normalize_exec_timeout_ms(self.timeout);
		let res = run_bootstrap(
			&target,
			&self.dir,
			self.name.as_deref(),
			self.force,
			!self.no_pull,
			timeout_ms,
		)?;

		if Cli::json() {
			println!("{}", serde_json::to_string_pretty(&res)?);
			if !res["ok"].as_bool().unwrap_or(false) {
				std::process::exit(1);
			}
			return Ok(());
		}

		argon_info!(
			"Bootstrapped {} ({} scripts, {} bytes, placeId={:?}, gameId={:?}, daemonRegistered={})",
			res["projectFile"].as_str().unwrap_or("?").bold(),
			res["scriptsPulled"].as_u64().unwrap_or(0),
			res["totalBytes"].as_u64().unwrap_or(0),
			res["placeId"].as_u64(),
			res["gameId"].as_u64(),
			res["daemonRegistered"].as_bool().unwrap_or(false),
		);
		Ok(())
	}
}

fn luau_quote(s: &str) -> String {
	serde_json::to_string(s).unwrap_or_else(|_| String::from("\"\""))
}

fn sanitize_segment(raw: &str) -> String {
	let cleaned: String = raw
		.chars()
		.map(|c| match c {
			'<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
			c if c.is_control() => '_',
			other => other,
		})
		.collect();
	let trimmed = cleaned.trim().trim_end_matches('.');
	if trimmed.is_empty() {
		String::from("Unnamed")
	} else {
		trimmed.to_owned()
	}
}

fn script_extension(class_name: &str) -> &'static str {
	match class_name {
		"Script" => "server.luau",
		"LocalScript" => "client.luau",
		_ => "luau",
	}
}

/// Computes the relative path under `src/` for an extracted Studio script.
pub fn script_relative_path(script: &ExtractedScript) -> PathBuf {
	let mut rel = PathBuf::from(sanitize_segment(&script.service));
	let ext = script_extension(&script.class_name);
	if script.segments.is_empty() {
		rel.push(format!("init.{ext}"));
		return rel;
	}
	let last_idx = script.segments.len() - 1;
	for seg in &script.segments[..last_idx] {
		rel.push(sanitize_segment(seg));
	}
	let leaf = sanitize_segment(&script.segments[last_idx]);
	if script.has_child_scripts {
		rel.push(&leaf);
		rel.push(format!("init.{ext}"));
	} else {
		rel.push(format!("{leaf}.{ext}"));
	}
	rel
}

/// Builds a clean `default.project.json` with `servePlaceIds`/`gameId` bound and
/// `$ignoreUnknownInstances: true` so existing 3D Studio assets are never touched.
pub fn build_bootstrap_project_json(
	name: &str,
	place_id: Option<u64>,
	game_id: Option<u64>,
	active_services: &BTreeSet<String>,
) -> Value {
	let mut tree = Map::new();
	tree.insert("$className".into(), json!("DataModel"));
	tree.insert("$ignoreUnknownInstances".into(), json!(true));

	let mut services_to_map: BTreeSet<String> = STANDARD_SERVICES.iter().map(|s| (*s).to_owned()).collect();
	for svc in active_services {
		services_to_map.insert(svc.clone());
	}

	for svc in services_to_map {
		if svc == "StarterPlayer" {
			tree.insert(
				"StarterPlayer".into(),
				json!({
					"$className": "StarterPlayer",
					"$ignoreUnknownInstances": true,
					"StarterPlayerScripts": {
						"$ignoreUnknownInstances": true,
						"$path": "src/StarterPlayer/StarterPlayerScripts"
					},
					"StarterCharacterScripts": {
						"$ignoreUnknownInstances": true,
						"$path": "src/StarterPlayer/StarterCharacterScripts"
					}
				}),
			);
		} else {
			tree.insert(
				svc.clone(),
				json!({
					"$ignoreUnknownInstances": true,
					"$path": format!("src/{svc}")
				}),
			);
		}
	}

	let mut root = Map::new();
	root.insert("name".into(), json!(name));
	if let Some(gid) = game_id.filter(|&id| id != 0) {
		root.insert("gameId".into(), json!(gid));
	}
	if let Some(pid) = place_id.filter(|&id| id != 0) {
		root.insert("servePlaceIds".into(), json!([pid]));
	}
	root.insert("tree".into(), Value::Object(tree));
	Value::Object(root)
}

struct BootstrapWriteResult {
	project_file: PathBuf,
	polaris_toml: PathBuf,
	scripts_pulled: usize,
	files_written: usize,
	written_paths: Vec<String>,
	total_bytes: usize,
	per_service: BTreeMap<String, usize>,
}

fn write_bootstrapped_workspace(
	game_dir: &Path,
	name: &str,
	place_id: Option<u64>,
	game_id: Option<u64>,
	scripts: &[ExtractedScript],
	force: bool,
) -> Result<BootstrapWriteResult> {
	let game_dir = util::strip_verbatim_prefix(game_dir);
	fs::create_dir_all(&game_dir).with_context(|| format!("Failed to create {}", game_dir.display()))?;

	let project_file = game_dir.join("default.project.json");
	if project_file.exists() && !force {
		bail!("{} already exists; pass `--force` to overwrite", project_file.display());
	}

	let src_root = game_dir.join("src");
	for svc in STANDARD_SERVICES {
		if *svc == "StarterPlayer" {
			fs::create_dir_all(src_root.join("StarterPlayer").join("StarterPlayerScripts"))?;
			fs::create_dir_all(src_root.join("StarterPlayer").join("StarterCharacterScripts"))?;
		} else {
			fs::create_dir_all(src_root.join(svc))?;
		}
	}

	let mut active_services: BTreeSet<String> = BTreeSet::new();
	let mut per_service_counts: BTreeMap<String, usize> = BTreeMap::new();
	let mut total_bytes: usize = 0;
	let mut written_paths: Vec<String> = Vec::new();

	for sc in scripts {
		active_services.insert(sc.service.clone());
		*per_service_counts.entry(sc.service.clone()).or_insert(0) += 1;

		let rel = script_relative_path(sc);
		let dest = src_root.join(&rel);
		if let Some(parent) = dest.parent() {
			fs::create_dir_all(parent)?;
		}
		total_bytes += sc.source.len();
		fs::write(&dest, &sc.source).with_context(|| format!("Failed to write {}", dest.display()))?;
		if dest.is_file() {
			let rel_str = dest
				.strip_prefix(&game_dir)
				.unwrap_or(&dest)
				.to_string_lossy()
				.replace('\\', "/");
			if !written_paths.contains(&rel_str) {
				written_paths.push(rel_str);
			}
		}
	}

	let project_json = build_bootstrap_project_json(name, place_id, game_id, &active_services);
	fs::write(&project_file, serde_json::to_string_pretty(&project_json)? + "\n")?;

	let polaris_toml = game_dir.join("polaris.toml");
	if !polaris_toml.exists() || force {
		fs::write(
			&polaris_toml,
			"# Generated by `polaris bootstrap --from-studio`\nscripts_only = true\n",
		)?;
	}

	let files_written = written_paths.len();
	Ok(BootstrapWriteResult {
		project_file,
		polaris_toml,
		scripts_pulled: scripts.len(),
		files_written,
		written_paths,
		total_bytes,
		per_service: per_service_counts,
	})
}

pub fn run_bootstrap(
	target: &client_util::TargetSession,
	raw_dir: &Path,
	name_override: Option<&str>,
	force: bool,
	pull_scripts: bool,
	timeout_ms: u64,
) -> Result<Value> {
	let game_dir = util::strip_verbatim_prefix(&raw_dir.resolve()?);
	let project_file_check = game_dir.join("default.project.json");
	if project_file_check.exists() && !force {
		bail!(
			"{} already exists; pass `--force` to overwrite",
			project_file_check.display()
		);
	}

	let token = format!("boot_{}", Uuid::new_v4().simple());
	// Always use `localhost` (never 127.0.0.1 / ::1): Roblox Studio 0.751+ blocks
	// raw loopback IPs with "Request to private/reserved IP addresses is not allowed".
	let daemon_base = crate::plugin_target::studio_safe_daemon_url(&target.address);
	let auth_token = util::read_token().unwrap_or_default();

	let mut services_luau = String::from("local SERVICES = {");
	for svc in STANDARD_SERVICES.iter().chain(EXTRA_SCRIPT_SERVICES.iter()) {
		services_luau.push_str(&format!("{}, ", luau_quote(svc)));
	}
	services_luau.push_str("}\n");

	let extract_luau = format!(
		r#"
local HttpService = game:GetService("HttpService")
local DAEMON = {daemon}
local AUTH_TOKEN = {auth}
local TOKEN = {token}
local PULL_SCRIPTS = {pull_scripts}
local CHUNK_BYTES = 700 * 1024
{services_luau}

local function isPolarisInternal(inst)
	return string.sub(inst.Name, 1, 17) == "__PolarisPlaytest"
end

local function hasDescendantScript(inst)
	for _, desc in ipairs(inst:GetDescendants()) do
		if desc:IsA("LuaSourceContainer") and not isPolarisInternal(desc) then
			return true
		end
	end
	return false
end

local scripts = {{}}
if PULL_SCRIPTS then
	for _, svcName in ipairs(SERVICES) do
		local okSvc, svc = pcall(function() return game:GetService(svcName) end)
		if okSvc and svc then
			local function walk(parent, segs)
				for _, child in ipairs(parent:GetChildren()) do
					if isPolarisInternal(child) then
						continue
					end
					local nextSegs = table.clone(segs)
					table.insert(nextSegs, child.Name)
					if child:IsA("LuaSourceContainer") then
						local okSrc, src = pcall(function() return (child :: any).Source end)
						table.insert(scripts, {{
							service = svcName,
							segments = nextSegs,
							className = child.ClassName,
							source = okSrc and type(src) == "string" and src or "",
							hasChildScripts = hasDescendantScript(child),
						}})
					end
					if #child:GetChildren() > 0 then
						walk(child, nextSegs)
					end
				end
			end
			walk(svc, {{}})
		end
	end
end

local payload = HttpService:JSONEncode({{
	placeId = game.PlaceId,
	gameId = game.GameId,
	placeName = game.Name,
	scripts = scripts,
}})

local totalLen = #payload
-- Small payloads return inline via the RPC channel itself (zero direct HttpService call);
-- larger places stream in 700 KB chunks over Studio-allowed `localhost`.
if totalLen <= 6000 then
	return {{
		ok = true,
		token = TOKEN,
		scriptCount = #scripts,
		payloadBytes = totalLen,
		inlinePayload = payload,
	}}
end

if totalLen <= CHUNK_BYTES then
	local headers = {{ ["Content-Type"] = "application/octet-stream" }}
	if AUTH_TOKEN ~= "" then
		headers["Authorization"] = "Bearer " .. AUTH_TOKEN
	end
	local resp = HttpService:RequestAsync({{
		Url = DAEMON .. "/snapshot-blob/" .. TOKEN,
		Method = "POST",
		Headers = headers,
		Body = payload,
	}})
	if not resp.Success then
		error("Bootstrap blob upload failed HTTP " .. tostring(resp.StatusCode) .. ": " .. tostring(resp.Body))
	end
else
	local totalChunks = math.ceil(totalLen / CHUNK_BYTES)
	for chunkIdx = 0, totalChunks - 1 do
		local startPos = chunkIdx * CHUNK_BYTES + 1
		local endPos = math.min(totalLen, (chunkIdx + 1) * CHUNK_BYTES)
		local headers = {{
			["Content-Type"] = "application/octet-stream",
			["X-Polaris-Chunk-Index"] = tostring(chunkIdx),
			["X-Polaris-Chunk-Total"] = tostring(totalChunks),
		}}
		if AUTH_TOKEN ~= "" then
			headers["Authorization"] = "Bearer " .. AUTH_TOKEN
		end
		local resp = HttpService:RequestAsync({{
			Url = DAEMON .. "/snapshot-blob/" .. TOKEN,
			Method = "POST",
			Headers = headers,
			Body = string.sub(payload, startPos, endPos),
		}})
		if not resp.Success then
			error("Bootstrap chunk " .. tostring(chunkIdx + 1) .. "/" .. tostring(totalChunks) .. " failed HTTP " .. tostring(resp.StatusCode))
		end
	end
end

return {{
	ok = true,
	token = TOKEN,
	scriptCount = #scripts,
	payloadBytes = totalLen,
}}
"#,
		daemon = luau_quote(&daemon_base),
		auth = luau_quote(&auth_token),
		token = luau_quote(&token),
		pull_scripts = if pull_scripts { "true" } else { "false" },
	);

	let exec_res = exec::run_exec(target, &extract_luau, "edit", timeout_ms, true, false, false)?;
	if !exec_res.ok {
		return Ok(json!({
			"ok": false,
			"errorCode": exec_res.error_code,
			"error": exec_res.error.unwrap_or_else(|| String::from("Studio bootstrap extraction failed")),
			"traceback": exec_res.traceback,
		}));
	}

	let client = client_util::shared_client();
	let extracted: StudioBootstrapPayload =
		if let Some(inline_json) = exec_res.result.get("inlinePayload").and_then(Value::as_str) {
			serde_json::from_str(inline_json).context("Failed to decode inline Studio bootstrap payload")?
		} else {
			let blob_url = format!("{}/snapshot-blob/{}", target.address, token);
			let resp = client_util::with_headers_timeout(client.get(&blob_url), target, 45_000).send()?;
			if !resp.status().is_success() {
				bail!("Failed to download bootstrap script bundle (HTTP {})", resp.status());
			}
			let raw_bytes = resp.bytes()?;
			let _ = client_util::with_headers_timeout(client.delete(&blob_url), target, 5_000).send();
			serde_json::from_slice(&raw_bytes).context("Failed to decode Studio bootstrap payload")?
		};

	let dir_name = game_dir
		.file_name()
		.and_then(|n| n.to_str())
		.filter(|s| !s.trim().is_empty())
		.map(str::to_owned);
	let project_name = name_override
		.map(str::trim)
		.filter(|s| !s.is_empty())
		.map(str::to_owned)
		.or(dir_name)
		.or_else(|| (!extracted.place_name.trim().is_empty()).then(|| extracted.place_name.clone()))
		.unwrap_or_else(|| String::from("BootstrappedGame"));

	let place_id = (extracted.place_id != 0).then_some(extracted.place_id);
	let game_id = (extracted.game_id != 0).then_some(extracted.game_id);

	let reported_script_count = exec_res
		.result
		.get("scriptCount")
		.and_then(Value::as_u64)
		.unwrap_or(0) as usize;

	let written = write_bootstrapped_workspace(&game_dir, &project_name, place_id, game_id, &extracted.scripts, force)?;
	let project_file = written.project_file;
	let polaris_toml = written.polaris_toml;
	let scripts_pulled = written.scripts_pulled;
	let files_written = written.files_written;
	let written_sample: Vec<String> = written.written_paths.iter().take(50).cloned().collect();
	let total_bytes = written.total_bytes;
	let per_service = written.per_service;

	// Post-write verification: never claim ok: true if Studio had scripts but 0 files hit disk
	if pull_scripts && (reported_script_count > 0 || scripts_pulled > 0) && files_written == 0 {
		return Ok(json!({
			"ok": false,
			"errorCode": "BOOTSTRAP_ZERO_FILES_WRITTEN",
			"error": format!(
				"Studio reported {} script(s) (decoded {}), but 0 `.luau` files were written to disk under {}",
				reported_script_count,
				scripts_pulled,
				game_dir.display()
			),
			"name": project_name,
			"directory": game_dir.to_string_lossy(),
			"projectFile": project_file.to_string_lossy(),
			"scriptsPulled": scripts_pulled,
			"filesWritten": 0,
			"writtenPaths": [],
		}));
	}

	// Auto-register the new project on any running multi-project/workspace daemon
	// (including the active target daemon even when it only had 1 mounted route so far)
	let mut daemon_registered = false;
	let mut registered_scripts_only: Option<bool> = None;
	let project_str = util::strip_verbatim_prefix(&project_file).to_string_lossy().to_string();
	let mut candidate_targets: Vec<client_util::TargetSession> = Vec::new();
	let mut seen_addrs: BTreeSet<String> = BTreeSet::new();

	if seen_addrs.insert(target.address.clone()) {
		candidate_targets.push(target.clone());
	}
	if let Ok(all) = sessions::get_all() {
		for (_sid, sess) in all {
			let Some(addr) = sess.get_address() else {
				continue;
			};
			if sess.projects.len() > 1 && seen_addrs.insert(addr.clone()) {
				candidate_targets.push(client_util::TargetSession {
					address: addr,
					project_header: None,
					session_id: None,
					pid: Some(sess.pid),
				});
			}
		}
	}

	for t in candidate_targets {
		// Check whether this daemon is a workspace/multi-project daemon before registering
		let is_workspace_or_multi = client_util::with_headers_timeout(
			client.get(format!("{}/status", t.address)),
			&t,
			2000,
		)
		.send()
		.ok()
		.and_then(|r| r.json::<Value>().ok())
		.is_some_and(|st| {
			st.get("multiProject").and_then(Value::as_bool).unwrap_or(false)
				|| st.get("workspaceDir").and_then(Value::as_str).is_some()
		});

		if !is_workspace_or_multi {
			continue;
		}

		if let Ok(resp) = client_util::with_headers_timeout(
			client
				.post(format!("{}/routes/register", t.address))
				.json(&json!({ "project": project_str, "scriptsOnly": true })),
			&t,
			3000,
		)
		.send()
		{
			if resp.status().is_success() {
				daemon_registered = true;
				if let Ok(info) = resp.json::<Value>() {
					registered_scripts_only = info.get("scriptsOnly").and_then(Value::as_bool);
				}
			}
		}
	}

	Ok(json!({
		"ok": true,
		"name": project_name,
		"directory": game_dir.to_string_lossy(),
		"projectFile": project_file.to_string_lossy(),
		"polarisToml": polaris_toml.to_string_lossy(),
		"placeId": place_id,
		"gameId": game_id,
		"scriptsPulled": scripts_pulled,
		"filesWritten": files_written,
		"writtenPaths": written_sample,
		"totalBytes": total_bytes,
		"services": per_service,
		"daemonRegistered": daemon_registered,
		"scriptsOnly": registered_scripts_only.unwrap_or(true),
	}))
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::project::Project;

	#[test]
	fn maps_script_paths_including_nested_init_scripts() {
		let leaf = ExtractedScript {
			service: "ServerScriptService".into(),
			segments: vec!["Systems".into(), "Combat".into()],
			class_name: "Script".into(),
			source: "print('hi')".into(),
			has_child_scripts: false,
		};
		assert_eq!(
			script_relative_path(&leaf),
			PathBuf::from("ServerScriptService/Systems/Combat.server.luau")
		);

		let parent_module = ExtractedScript {
			service: "ReplicatedStorage".into(),
			segments: vec!["Modules".into(), "RodKit".into()],
			class_name: "ModuleScript".into(),
			source: "return {}".into(),
			has_child_scripts: true,
		};
		assert_eq!(
			script_relative_path(&parent_module),
			PathBuf::from("ReplicatedStorage/Modules/RodKit/init.luau")
		);
	}

	#[test]
	fn writes_valid_bootstrapped_project_on_disk() {
		let root = std::env::temp_dir().join(format!("polaris_bootstrap_test_{}", std::process::id()));
		let _ = fs::remove_dir_all(&root);

		let scripts = vec![
			ExtractedScript {
				service: "ServerScriptService".into(),
				segments: vec!["Main".into()],
				class_name: "Script".into(),
				source: "print('server')\n".into(),
				has_child_scripts: false,
			},
			ExtractedScript {
				service: "StarterPlayer".into(),
				segments: vec!["StarterPlayerScripts".into(), "ClientInit".into()],
				class_name: "LocalScript".into(),
				source: "print('client')\n".into(),
				has_child_scripts: false,
			},
			ExtractedScript {
				service: "Workspace".into(),
				segments: vec!["MapLogic".into()],
				class_name: "ModuleScript".into(),
				source: "return {}\n".into(),
				has_child_scripts: false,
			},
		];

		let written = write_bootstrapped_workspace(
			&root,
			"CafeRush",
			Some(132206999939126),
			Some(10781951102),
			&scripts,
			false,
		)
		.unwrap();
		let proj_file = written.project_file;
		let toml_file = written.polaris_toml;
		let count = written.scripts_pulled;
		let per_svc = written.per_service;

		assert_eq!(count, 3);
		assert_eq!(per_svc.get("ServerScriptService"), Some(&1));
		assert!(toml_file.is_file());
		assert!(root.join("src/ServerScriptService/Main.server.luau").is_file());
		assert!(root
			.join("src/StarterPlayer/StarterPlayerScripts/ClientInit.client.luau")
			.is_file());
		assert!(root.join("src/Workspace/MapLogic.luau").is_file());

		let loaded = Project::load(&proj_file).unwrap();
		assert_eq!(loaded.name, "CafeRush");
		assert_eq!(loaded.place_ids, vec![132206999939126]);
		assert_eq!(loaded.game_id, Some(10781951102));
		assert!(loaded.is_place());

		let _ = fs::remove_dir_all(&root);
	}
}
