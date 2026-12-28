use anyhow::{bail, Context, Result};
use chrono::Local;
use clap::{Parser, Subcommand};
use colored::Colorize;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
	collections::BTreeMap,
	fs,
	path::{Path, PathBuf},
};
use uuid::Uuid;

use crate::{
	argon_error, argon_info, argon_warn,
	cli::{client_util, exec, Cli},
	core::hash::sha256_hex,
	ext::PathExt,
	util,
};

const DEFAULT_SNAPSHOT_PATHS: &[(&str, bool)] = &[
	("StarterGui", false),
	("Lighting", false),
	("Workspace.Map", true),
	("ReplicatedStorage.Assets", true),
];

/// Native Roblox Studio snapshot/restore using `SerializationService:SerializeInstancesAsync`
#[derive(Parser)]
pub struct Snapshot {
	#[command(subcommand)]
	command: SnapshotCommand,
}

#[derive(Subcommand)]
enum SnapshotCommand {
	/// Serialize StarterGui, Lighting, Workspace.Map, ReplicatedStorage.Assets, and extra Studio paths to `.rbxm` snapshots
	Create {
		/// Snapshot name (defaults to timestamp `snap_YYYYMMDD_HHMMSS`)
		#[arg()]
		name: Option<String>,

		/// Override default Studio paths to snapshot (comma-separated or repeated)
		#[arg(short = 'p', long = "paths", value_delimiter = ',')]
		paths: Vec<String>,

		/// Extra Studio paths to include alongside defaults (e.g. Workspace.Map,ReplicatedStorage.Assets)
		#[arg(short = 'i', long = "include", value_delimiter = ',')]
		include: Vec<String>,

		/// Directory to store snapshots (defaults to `<project>/.polaris/snapshots`)
		#[arg(short = 'o', long = "dir")]
		dir: Option<PathBuf>,

		/// Project path (for multi-project routing and default snapshot folder)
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
	},
	/// Restore a previously created Studio snapshot using `SerializationService:DeserializeInstancesAsync`
	Restore(RestoreArgs),
	/// List available snapshots on disk
	List {
		/// Directory containing snapshots
		#[arg(short = 'o', long = "dir")]
		dir: Option<PathBuf>,

		/// Project path
		#[arg(long)]
		project: Option<PathBuf>,
	},
}

/// Top-level alias `polaris restore <name>` for `polaris snapshot restore <name>`
#[derive(Parser)]
pub struct RestoreArgs {
	/// Snapshot name (`latest` restores the newest snapshot) or path to snapshot directory / manifest.json
	#[arg()]
	snapshot: String,

	/// Optional subset of paths from the snapshot to restore (restores all if omitted)
	#[arg(short = 'p', long = "paths", value_delimiter = ',')]
	paths: Vec<String>,

	/// Keep existing children instead of replacing them before restoring
	#[arg(long = "no-replace")]
	no_replace: bool,

	/// Directory containing snapshots
	#[arg(short = 'o', long = "dir")]
	dir: Option<PathBuf>,

	/// Project path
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotEntryMeta {
	pub path: String,
	pub kind: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub parent_path: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub instance_name: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub file: Option<String>,
	pub instance_count: usize,
	pub bytes: usize,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub sha256: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub lighting_props: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotManifest {
	pub name: String,
	pub created_at: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub place_id: Option<u64>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub game_id: Option<u64>,
	pub entries: Vec<SnapshotEntryMeta>,
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub skip_reasons: BTreeMap<String, String>,
}

impl Snapshot {
	pub fn main(self) -> Result<()> {
		match self.command {
			SnapshotCommand::Create {
				name,
				paths,
				include,
				dir,
				project,
				session,
				host,
				port,
			} => {
				let project_path = client_util::resolve_optional_project(project);
				let target = client_util::resolve_target(project_path.as_deref(), session, host, port)?;
				let snap_root = resolve_snapshots_root(dir, project_path.as_deref())?;
				let res = run_snapshot_create_with_include(&target, name, paths, include, &snap_root)?;
				let ok = res["ok"].as_bool().unwrap_or(false);
				if Cli::json() {
					println!("{}", serde_json::to_string_pretty(&res)?);
					if !ok {
						std::process::exit(1);
					}
					return Ok(());
				}
				if ok {
					argon_info!(
						"Snapshot '{}' created at {} ({} path(s), {} bytes)",
						res["name"].as_str().unwrap_or("?").bold(),
						res["directory"].as_str().unwrap_or("?"),
						res["entries"].as_array().map_or(0, Vec::len),
						res["totalBytes"].as_u64().unwrap_or(0),
					);
					if let Some(reasons) = res["skipReasons"].as_object() {
						for (path, reason) in reasons {
							argon_warn!("Skipped {}: {}", path, reason.as_str().unwrap_or("unknown reason"));
						}
					}
				} else {
					argon_error!("Snapshot create failed: {}", res["error"].as_str().unwrap_or("unknown"));
					std::process::exit(1);
				}
				Ok(())
			}
			SnapshotCommand::Restore(args) => args.main(),
			SnapshotCommand::List { dir, project } => {
				let project_path = client_util::resolve_optional_project(project);
				let snap_root = resolve_snapshots_root(dir, project_path.as_deref())?;
				let res = run_snapshot_list(&snap_root)?;
				if Cli::json() {
					println!("{}", serde_json::to_string_pretty(&res)?);
					return Ok(());
				}
				let items = res["snapshots"].as_array().cloned().unwrap_or_default();
				if items.is_empty() {
					argon_info!("No snapshots found in {}", snap_root.display());
				} else {
					argon_info!("Snapshots in {} ({}):", snap_root.display(), items.len());
					for item in items {
						println!(
							"  {} ({}) - {} path(s)",
							item["name"].as_str().unwrap_or("?").bold(),
							item["createdAt"].as_str().unwrap_or("-"),
							item["entryCount"].as_u64().unwrap_or(0)
						);
					}
				}
				Ok(())
			}
		}
	}
}

impl RestoreArgs {
	pub fn main(self) -> Result<()> {
		let project_path = client_util::resolve_optional_project(self.project);
		let target = client_util::resolve_target(project_path.as_deref(), self.session, self.host, self.port)?;
		let snap_root = resolve_snapshots_root(self.dir, project_path.as_deref())?;
		let res = run_snapshot_restore(&target, &self.snapshot, &self.paths, !self.no_replace, &snap_root)?;
		let ok = res["ok"].as_bool().unwrap_or(false);
		if Cli::json() {
			println!("{}", serde_json::to_string_pretty(&res)?);
			if !ok {
				std::process::exit(1);
			}
			return Ok(());
		}
		if ok {
			argon_info!(
				"Restored snapshot '{}' ({} path(s), {} instances)",
				res["name"].as_str().unwrap_or(&self.snapshot).bold(),
				res["restoredPaths"].as_array().map_or(0, Vec::len),
				res["restoredInstances"].as_u64().unwrap_or(0),
			);
		} else {
			argon_error!(
				"Snapshot restore failed: {}",
				res["error"].as_str().unwrap_or("unknown")
			);
			std::process::exit(1);
		}
		Ok(())
	}
}

pub fn resolve_snapshots_root(dir_override: Option<PathBuf>, project_path: Option<&Path>) -> Result<PathBuf> {
	if let Some(d) = dir_override {
		return d.resolve();
	}
	if let Some(proj) = project_path {
		return Ok(proj.get_parent().join(".polaris").join("snapshots"));
	}
	if let Some(base) = directories::BaseDirs::new() {
		return Ok(base.data_local_dir().join("Polaris").join("snapshots"));
	}
	Ok(std::env::current_dir()?.join(".polaris").join("snapshots"))
}

fn sanitize_filename(raw: &str) -> String {
	let cleaned: String = raw
		.chars()
		.map(|c| {
			if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
				c
			} else {
				'_'
			}
		})
		.collect();
	let trimmed = cleaned.trim_matches('_');
	if trimmed.is_empty() {
		String::from("snapshot")
	} else {
		trimmed.to_owned()
	}
}

fn luau_quote(s: &str) -> String {
	serde_json::to_string(s).unwrap_or_else(|_| String::from("\"\""))
}

pub fn run_snapshot_list(snap_root: &Path) -> Result<Value> {
	if !snap_root.is_dir() {
		return Ok(json!({
			"ok": true,
			"directory": snap_root.to_string_lossy(),
			"snapshots": [],
		}));
	}

	let mut list: Vec<Value> = Vec::new();
	for entry in fs::read_dir(snap_root)?.flatten() {
		let path = entry.path();
		if !path.is_dir() {
			continue;
		}
		let manifest_path = path.join("manifest.json");
		if !manifest_path.is_file() {
			continue;
		}
		if let Ok(raw) = fs::read_to_string(&manifest_path) {
			if let Ok(m) = serde_json::from_str::<SnapshotManifest>(&raw) {
				let total_bytes: usize = m.entries.iter().map(|e| e.bytes).sum();
				list.push(json!({
					"name": m.name,
					"createdAt": m.created_at,
					"placeId": m.place_id,
					"gameId": m.game_id,
					"entryCount": m.entries.len(),
					"paths": m.entries.iter().map(|e| e.path.clone()).collect::<Vec<_>>(),
					"totalBytes": total_bytes,
					"directory": path.to_string_lossy(),
				}));
			}
		}
	}

	list.sort_by(|a, b| {
		b["createdAt"]
			.as_str()
			.unwrap_or("")
			.cmp(a["createdAt"].as_str().unwrap_or(""))
	});

	Ok(json!({
		"ok": true,
		"directory": snap_root.to_string_lossy(),
		"snapshots": list,
	}))
}

#[allow(dead_code)]
pub fn run_snapshot_create(
	target: &client_util::TargetSession,
	name: Option<String>,
	paths: Vec<String>,
	snap_root: &Path,
) -> Result<Value> {
	run_snapshot_create_with_include(target, name, paths, Vec::new(), snap_root)
}

pub fn run_snapshot_create_with_include(
	target: &client_util::TargetSession,
	name: Option<String>,
	paths: Vec<String>,
	include: Vec<String>,
	snap_root: &Path,
) -> Result<Value> {
	let snap_name = name
		.filter(|s| !s.trim().is_empty())
		.map(|s| sanitize_filename(&s))
		.unwrap_or_else(|| format!("snap_{}", Local::now().format("%Y%m%d_%H%M%S")));

	let mut raw_paths: Vec<(String, bool)> = if paths.is_empty() {
		DEFAULT_SNAPSHOT_PATHS
			.iter()
			.map(|(p, opt)| ((*p).to_owned(), *opt))
			.collect()
	} else {
		paths
			.into_iter()
			.map(|s| s.trim().to_owned())
			.filter(|s| !s.is_empty())
			.map(|p| (p, false))
			.collect()
	};

	for inc in include {
		let trimmed = inc.trim().to_owned();
		if trimmed.is_empty() {
			continue;
		}
		if let Some(existing) = raw_paths.iter_mut().find(|(p, _)| p.eq_ignore_ascii_case(&trimmed)) {
			// Explicit --include promotes an optional default path to required
			existing.1 = false;
		} else {
			raw_paths.push((trimmed, false));
		}
	}

	let mut plan: Vec<(String, bool, String, String)> = Vec::with_capacity(raw_paths.len());
	for (idx, (p, optional)) in raw_paths.iter().enumerate() {
		let token = format!("snap_up_{}_{}", Uuid::new_v4().simple(), idx);
		let safe_file = format!("{}_{}.rbxm", idx, sanitize_filename(p));
		plan.push((p.clone(), *optional, token, safe_file));
	}

	let daemon_base = crate::plugin_target::studio_safe_daemon_url(&target.address);
	let auth_token = util::read_token().unwrap_or_default();

	let mut plan_luau = String::from("local PLAN = {\n");
	for (path, optional, token, _) in &plan {
		plan_luau.push_str(&format!(
			"\t{{ path = {}, optional = {}, token = {} }},\n",
			luau_quote(path),
			if *optional { "true" } else { "false" },
			luau_quote(token)
		));
	}
	plan_luau.push_str("}\n");

	let script = format!(
		r#"
local HttpService = game:GetService("HttpService")
local SerializationService = game:GetService("SerializationService")
local DAEMON = {daemon}
local AUTH_TOKEN = {auth}
{plan_luau}

local CHUNK_BYTES = 700 * 1024

local function listChildNames(parentInst, maxCount)
	local names = {{}}
	local children = parentInst:GetChildren()
	for i = 1, math.min(#children, maxCount or 10) do
		table.insert(names, children[i].Name)
	end
	if #children > (maxCount or 10) then
		table.insert(names, "... +" .. tostring(#children - (maxCount or 10)) .. " more")
	end
	return table.concat(names, ", ")
end

local function resolvePath(pathStr)
	local cleaned = string.gsub(pathStr, "^game%.", "")
	local segs = string.split(cleaned, ".")
	if #segs == 0 or segs[1] == "" then
		return nil, "Empty path"
	end
	local okSvc, cur = pcall(function() return game:GetService(segs[1]) end)
	if not okSvc or not cur then
		cur = game:FindFirstChild(segs[1])
	end
	if not cur then
		return nil, "Root not found: " .. segs[1]
	end
	for i = 2, #segs do
		local nextInst = cur:FindFirstChild(segs[i])
		if not nextInst then
			local siblings = listChildNames(cur, 10)
			local hint = siblings ~= "" and (" (children of " .. cur:GetFullName() .. ": " .. siblings .. ")") or (" (" .. cur:GetFullName() .. " has no children)")
			return nil, "Missing segment '" .. segs[i] .. "' in " .. pathStr .. hint
		end
		cur = nextInst
	end
	return cur, nil
end

local function uploadBlob(token, rawStr)
	local totalLen = #rawStr
	if totalLen <= CHUNK_BYTES then
		local headers = {{ ["Content-Type"] = "application/octet-stream" }}
		if AUTH_TOKEN ~= "" then
			headers["Authorization"] = "Bearer " .. AUTH_TOKEN
		end
		local okHttp, resp = pcall(function()
			return HttpService:RequestAsync({{
				Url = DAEMON .. "/snapshot-blob/" .. token,
				Method = "POST",
				Headers = headers,
				Body = rawStr,
			}})
		end)
		if not okHttp then
			return false, "HTTP upload failed (" .. tostring(totalLen) .. " bytes): " .. tostring(resp)
		elseif not resp.Success then
			return false, "HTTP upload status " .. tostring(resp.StatusCode) .. ": " .. tostring(resp.Body)
		end
		return true, nil
	end

	local totalChunks = math.ceil(totalLen / CHUNK_BYTES)
	for chunkIdx = 0, totalChunks - 1 do
		local startPos = chunkIdx * CHUNK_BYTES + 1
		local endPos = math.min(totalLen, (chunkIdx + 1) * CHUNK_BYTES)
		local slice = string.sub(rawStr, startPos, endPos)
		local headers = {{
			["Content-Type"] = "application/octet-stream",
			["X-Polaris-Chunk-Index"] = tostring(chunkIdx),
			["X-Polaris-Chunk-Total"] = tostring(totalChunks),
		}}
		if AUTH_TOKEN ~= "" then
			headers["Authorization"] = "Bearer " .. AUTH_TOKEN
		end
		local okHttp, resp = pcall(function()
			return HttpService:RequestAsync({{
				Url = DAEMON .. "/snapshot-blob/" .. token,
				Method = "POST",
				Headers = headers,
				Body = slice,
			}})
		end)
		if not okHttp then
			return false, "HTTP chunk " .. tostring(chunkIdx + 1) .. "/" .. tostring(totalChunks) .. " upload failed: " .. tostring(resp)
		elseif not resp.Success then
			return false, "HTTP chunk " .. tostring(chunkIdx + 1) .. "/" .. tostring(totalChunks) .. " status " .. tostring(resp.StatusCode) .. ": " .. tostring(resp.Body)
		end
	end
	return true, nil
end

local function diagnoseSerializeFailure(inst, toSerialize, baseErr)
	local probes = (inst.Parent == game) and toSerialize or inst:GetChildren()
	local bad = {{}}
	for _, child in ipairs(probes) do
		if child.Archivable then
			local okChild, childErr = pcall(function()
				return SerializationService:SerializeInstancesAsync({{ child }})
			end)
			if not okChild then
				table.insert(bad, child.Name .. " [" .. child.ClassName .. "]: " .. tostring(childErr))
				if #bad >= 3 then
					break
				end
			end
		end
	end
	if #bad > 0 then
		return baseErr .. " (failing children: " .. table.concat(bad, "; ") .. ")"
	end
	return baseErr
end

local function colorToTbl(c)
	return {{ r = c.R, g = c.G, b = c.B }}
end

local function captureLightingProps(lighting)
	local props = {{}}
	local scalarKeys = {{
		"Brightness", "ClockTime", "EnvironmentDiffuseScale", "EnvironmentSpecularScale",
		"ExposureCompensation", "FogEnd", "FogStart", "GeographicLatitude",
		"GlobalShadows", "ShadowSoftness",
	}}
	for _, k in ipairs(scalarKeys) do
		local ok, val = pcall(function() return (lighting :: any)[k] end)
		if ok then
			props[k] = val
		end
	end
	local colorKeys = {{ "Ambient", "OutdoorAmbient", "ColorShift_Bottom", "ColorShift_Top", "FogColor" }}
	for _, k in ipairs(colorKeys) do
		local ok, val = pcall(function() return (lighting :: any)[k] end)
		if ok and typeof(val) == "Color3" then
			props[k] = colorToTbl(val)
		end
	end
	return props
end

local results = {{}}
for _, item in ipairs(PLAN) do
	local inst, resolveErr = resolvePath(item.path)
	if not inst then
		if item.optional then
			table.insert(results, {{
				path = item.path,
				ok = true,
				skipped = true,
				reason = resolveErr,
			}})
		else
			table.insert(results, {{
				path = item.path,
				ok = false,
				error = resolveErr,
			}})
		end
	else
		local isService = (inst.Parent == game)
		local toSerialize = {{}}
		local nonArchivableCount = 0
		if isService then
			for _, child in ipairs(inst:GetChildren()) do
				if child.Archivable then
					table.insert(toSerialize, child)
				else
					nonArchivableCount += 1
				end
			end
		else
			if inst.Archivable then
				table.insert(toSerialize, inst)
			else
				nonArchivableCount += 1
			end
		end

		if not isService and not inst.Archivable then
			local reason = "Instance '" .. item.path .. "' has Archivable = false"
			if item.optional then
				table.insert(results, {{
					path = item.path,
					ok = true,
					skipped = true,
					reason = reason,
				}})
			else
				table.insert(results, {{
					path = item.path,
					ok = false,
					error = reason,
				}})
			end
		else
			local lightingProps = nil
			if inst:IsA("Lighting") then
				lightingProps = captureLightingProps(inst)
			end

			local uploaded = false
			local bytesLen = 0
			local serErr = nil

			if #toSerialize > 0 then
				local okSer, bufOrErr = pcall(function()
					return SerializationService:SerializeInstancesAsync(toSerialize)
				end)
				if not okSer then
					serErr = diagnoseSerializeFailure(
						inst,
						toSerialize,
						"SerializeInstancesAsync failed: " .. tostring(bufOrErr)
					)
				else
					local rawStr = buffer.tostring(bufOrErr)
					bytesLen = #rawStr
					local okUp, upErr = uploadBlob(item.token, rawStr)
					if not okUp then
						serErr = upErr
					else
						uploaded = true
					end
				end
			end

			table.insert(results, {{
				path = item.path,
				token = item.token,
				ok = serErr == nil,
				error = serErr,
				kind = isService and "children" or "instance",
				parentPath = (not isService and inst.Parent) and inst.Parent:GetFullName() or nil,
				instanceName = inst.Name,
				instanceCount = #toSerialize,
				nonArchivableSkipped = nonArchivableCount,
				bytes = bytesLen,
				uploaded = uploaded,
				lightingProps = lightingProps,
			}})
		end
	end
end

return {{
	ok = true,
	placeId = game.PlaceId,
	gameId = game.GameId,
	entries = results,
}}
"#,
		daemon = luau_quote(&daemon_base),
		auth = luau_quote(&auth_token),
	);

	let exec_res = exec::run_exec(target, &script, "edit", 90_000, true, false, false)?;
	if !exec_res.ok {
		return Ok(json!({
			"ok": false,
			"error": exec_res.error.unwrap_or_else(|| String::from("Studio snapshot execution failed")),
			"traceback": exec_res.traceback,
		}));
	}

	let snap_dir = snap_root.join(&snap_name);
	fs::create_dir_all(&snap_dir).with_context(|| format!("Failed to create {}", snap_dir.display()))?;

	let client = client_util::shared_client();
	let studio_entries = exec_res
		.result
		.get("entries")
		.and_then(Value::as_array)
		.cloned()
		.unwrap_or_default();

	let mut manifest_entries: Vec<SnapshotEntryMeta> = Vec::new();
	let mut skipped: Vec<String> = Vec::new();
	let mut skip_reasons: BTreeMap<String, String> = BTreeMap::new();
	let mut skipped_details: Vec<Value> = Vec::new();
	let mut errors: Vec<String> = Vec::new();
	let mut total_bytes: usize = 0;

	for (idx, entry) in studio_entries.iter().enumerate() {
		let path_str = entry.get("path").and_then(Value::as_str).unwrap_or("").to_owned();
		if entry.get("skipped").and_then(Value::as_bool) == Some(true) {
			let reason = entry
				.get("reason")
				.and_then(Value::as_str)
				.filter(|s| !s.trim().is_empty())
				.unwrap_or("Optional path was not found in Studio")
				.to_owned();
			skipped.push(path_str.clone());
			skip_reasons.insert(path_str.clone(), reason.clone());
			skipped_details.push(json!({
				"path": path_str,
				"skipReason": reason,
			}));
			continue;
		}
		if !entry.get("ok").and_then(Value::as_bool).unwrap_or(false) {
			errors.push(format!(
				"{path_str}: {}",
				entry.get("error").and_then(Value::as_str).unwrap_or("unknown error")
			));
			continue;
		}
		let kind = entry
			.get("kind")
			.and_then(Value::as_str)
			.unwrap_or("children")
			.to_owned();
		let parent_path = entry.get("parentPath").and_then(Value::as_str).map(str::to_owned);
		let instance_name = entry.get("instanceName").and_then(Value::as_str).map(str::to_owned);
		let instance_count = entry.get("instanceCount").and_then(Value::as_u64).unwrap_or(0) as usize;
		let lighting_props = entry.get("lightingProps").filter(|v| !v.is_null()).cloned();
		let uploaded = entry.get("uploaded").and_then(Value::as_bool).unwrap_or(false);

		let mut saved_file: Option<String> = None;
		let mut saved_bytes: usize = 0;
		let mut saved_sha: Option<String> = None;

		if uploaded {
			let token = entry
				.get("token")
				.and_then(Value::as_str)
				.unwrap_or_else(|| plan.get(idx).map(|t| t.2.as_str()).unwrap_or(""));
			let safe_file = plan
				.get(idx)
				.map(|t| t.3.clone())
				.unwrap_or_else(|| format!("{idx}_{}.rbxm", sanitize_filename(&path_str)));

			let blob_url = format!("{}/snapshot-blob/{}", target.address, token);
			let resp = client_util::with_headers_timeout(client.get(&blob_url), target, 45_000).send()?;
			if !resp.status().is_success() {
				errors.push(format!("{path_str}: failed to download blob (HTTP {})", resp.status()));
				continue;
			}
			let bytes = resp.bytes()?;
			saved_bytes = bytes.len();
			total_bytes += saved_bytes;
			saved_sha = Some(sha256_hex(&bytes));
			fs::write(snap_dir.join(&safe_file), &bytes)?;
			saved_file = Some(safe_file);

			let _ = client_util::with_headers_timeout(client.delete(&blob_url), target, 5_000).send();
		}

		manifest_entries.push(SnapshotEntryMeta {
			path: path_str,
			kind,
			parent_path,
			instance_name,
			file: saved_file,
			instance_count,
			bytes: saved_bytes,
			sha256: saved_sha,
			lighting_props,
		});
	}

	let manifest = SnapshotManifest {
		name: snap_name.clone(),
		created_at: Local::now().to_rfc3339(),
		place_id: exec_res
			.result
			.get("placeId")
			.and_then(Value::as_u64)
			.filter(|&id| id != 0),
		game_id: exec_res
			.result
			.get("gameId")
			.and_then(Value::as_u64)
			.filter(|&id| id != 0),
		entries: manifest_entries.clone(),
		skip_reasons: skip_reasons.clone(),
	};
	fs::write(
		snap_dir.join("manifest.json"),
		serde_json::to_string_pretty(&manifest)? + "\n",
	)?;

	let ok = errors.is_empty() && !manifest_entries.is_empty();
	Ok(json!({
		"ok": ok,
		"name": snap_name,
		"directory": snap_dir.to_string_lossy(),
		"manifest": snap_dir.join("manifest.json").to_string_lossy(),
		"totalBytes": total_bytes,
		"entries": manifest_entries,
		"skipped": skipped,
		"skipReasons": skip_reasons,
		"skippedDetails": skipped_details,
		"errors": errors,
	}))
}

fn resolve_snapshot_dir(selector: &str, snap_root: &Path) -> Result<PathBuf> {
	if selector.eq_ignore_ascii_case("latest") {
		let listed = run_snapshot_list(snap_root)?;
		let first = listed["snapshots"]
			.as_array()
			.and_then(|a| a.first())
			.and_then(|v| v["directory"].as_str())
			.ok_or_else(|| anyhow::anyhow!("No snapshots found in {}", snap_root.display()))?;
		return Ok(PathBuf::from(first));
	}

	let direct = Path::new(selector);
	if direct.is_file() && direct.file_name().and_then(|n| n.to_str()) == Some("manifest.json") {
		if let Some(parent) = direct.parent() {
			return Ok(parent.to_path_buf());
		}
	}
	if direct.is_dir() && direct.join("manifest.json").is_file() {
		return Ok(direct.to_path_buf());
	}

	let by_name = snap_root.join(selector);
	if by_name.is_dir() && by_name.join("manifest.json").is_file() {
		return Ok(by_name);
	}

	bail!(
		"Snapshot '{}' not found (checked '{}' and '{}')",
		selector,
		direct.display(),
		by_name.display()
	);
}

pub fn run_snapshot_restore(
	target: &client_util::TargetSession,
	selector: &str,
	filter_paths: &[String],
	replace: bool,
	snap_root: &Path,
) -> Result<Value> {
	let snap_dir = resolve_snapshot_dir(selector, snap_root)?;
	let manifest_path = snap_dir.join("manifest.json");
	let manifest: SnapshotManifest = serde_json::from_str(&fs::read_to_string(&manifest_path)?)
		.with_context(|| format!("Failed to parse {}", manifest_path.display()))?;

	let selected_entries: Vec<&SnapshotEntryMeta> = if filter_paths.is_empty() {
		manifest.entries.iter().collect()
	} else {
		manifest
			.entries
			.iter()
			.filter(|e| filter_paths.iter().any(|f| f.eq_ignore_ascii_case(&e.path)))
			.collect()
	};

	if selected_entries.is_empty() {
		bail!("No matching paths found in snapshot '{}'", manifest.name);
	}

	let client = client_util::shared_client();
	let mut uploaded_tokens: Vec<String> = Vec::new();
	let mut plan_items: Vec<Value> = Vec::new();

	for (idx, entry) in selected_entries.iter().enumerate() {
		let mut token: Option<String> = None;
		if let Some(ref file_name) = entry.file {
			let file_path = snap_dir.join(file_name);
			let bytes = fs::read(&file_path)
				.with_context(|| format!("Missing snapshot binary file {}", file_path.display()))?;
			let tok = format!("snap_down_{}_{}", Uuid::new_v4().simple(), idx);
			let blob_url = format!("{}/snapshot-blob/{}", target.address, tok);
			let resp = client_util::with_headers_timeout(
				client
					.post(&blob_url)
					.header("Content-Type", "application/octet-stream")
					.body(bytes),
				target,
				30_000,
			)
			.send()?;
			if !resp.status().is_success() {
				bail!(
					"Failed to stage snapshot blob for {} on daemon (HTTP {})",
					entry.path,
					resp.status()
				);
			}
			uploaded_tokens.push(tok.clone());
			token = Some(tok);
		}

		plan_items.push(json!({
			"path": entry.path,
			"kind": entry.kind,
			"parentPath": entry.parent_path,
			"instanceName": entry.instance_name,
			"token": token,
			"lightingProps": entry.lighting_props,
		}));
	}

	let daemon_base = crate::plugin_target::studio_safe_daemon_url(&target.address);
	let auth_token = util::read_token().unwrap_or_default();
	let plan_json = serde_json::to_string(&plan_items)?;

	let script = format!(
		r#"
local HttpService = game:GetService("HttpService")
local SerializationService = game:GetService("SerializationService")
local ChangeHistoryService = game:GetService("ChangeHistoryService")
local DAEMON = {daemon}
local AUTH_TOKEN = {auth}
local REPLACE = {replace}
local PLAN = HttpService:JSONDecode({plan_json})

local function resolvePath(pathStr)
	local cleaned = string.gsub(pathStr, "^game%.", "")
	local segs = string.split(cleaned, ".")
	if #segs == 0 or segs[1] == "" then
		return nil, "Empty path"
	end
	local okSvc, cur = pcall(function() return game:GetService(segs[1]) end)
	if not okSvc or not cur then
		cur = game:FindFirstChild(segs[1])
	end
	if not cur then
		return nil, "Root not found: " .. segs[1]
	end
	for i = 2, #segs do
		cur = cur:FindFirstChild(segs[i])
		if not cur then
			return nil, "Missing segment '" .. segs[i] .. "' in " .. pathStr
		end
	end
	return cur, nil
end

local function applyLightingProps(lighting, props)
	if type(props) ~= "table" then
		return
	end
	for k, v in pairs(props) do
		if type(v) == "table" and v.r ~= nil and v.g ~= nil and v.b ~= nil then
			pcall(function() (lighting :: any)[k] = Color3.new(v.r, v.g, v.b) end)
		else
			pcall(function() (lighting :: any)[k] = v end)
		end
	end
end

local rec = ChangeHistoryService:TryBeginRecording("Polaris: Restore Snapshot")
local restoredPaths = {{}}
local restoredInstances = 0
local errors = {{}}

for _, item in ipairs(PLAN) do
	local okItem, errItem = pcall(function()
		local targetParent = nil
		if item.kind == "children" then
			local svc, err = resolvePath(item.path)
			if not svc then
				error(err or ("Target service not found: " .. tostring(item.path)))
			end
			targetParent = svc
			if REPLACE then
				for _, child in ipairs(svc:GetChildren()) do
					if child.Archivable then
						pcall(function() child:Destroy() end)
					end
				end
			end
		else
			local parentPath = item.parentPath
			if not parentPath then
				error("Missing parentPath for instance entry " .. tostring(item.path))
			end
			local parentInst, err = resolvePath(parentPath)
			if not parentInst then
				error(err or ("Target parent not found: " .. tostring(parentPath)))
			end
			targetParent = parentInst
			if REPLACE and item.instanceName then
				local existing = parentInst:FindFirstChild(item.instanceName)
				if existing and existing.Archivable then
					pcall(function() existing:Destroy() end)
				end
			end
		end

		if item.token then
			local headers = {{}}
			if AUTH_TOKEN ~= "" then
				headers["Authorization"] = "Bearer " .. AUTH_TOKEN
			end
			local resp = HttpService:RequestAsync({{
				Url = DAEMON .. "/snapshot-blob/" .. item.token,
				Method = "GET",
				Headers = headers,
			}})
			if not resp.Success then
				error("Failed to fetch blob HTTP " .. tostring(resp.StatusCode))
			end
			local buf = buffer.fromstring(resp.Body)
			local instances = SerializationService:DeserializeInstancesAsync(buf)
			for _, inst in ipairs(instances) do
				inst.Parent = targetParent
				restoredInstances += 1
			end
		end

		if item.lightingProps and targetParent:IsA("Lighting") then
			applyLightingProps(targetParent, item.lightingProps)
		end

		table.insert(restoredPaths, item.path)
	end)
	if not okItem then
		table.insert(errors, tostring(item.path) .. ": " .. tostring(errItem))
	end
end

if rec then
	ChangeHistoryService:FinishRecording(
		rec,
		#errors == 0 and Enum.FinishRecordingOperation.Commit or Enum.FinishRecordingOperation.Cancel
	)
end

return {{
	ok = #errors == 0,
	restoredPaths = restoredPaths,
	restoredInstances = restoredInstances,
	errors = errors,
}}
"#,
		daemon = luau_quote(&daemon_base),
		auth = luau_quote(&auth_token),
		replace = if replace { "true" } else { "false" },
		plan_json = luau_quote(&plan_json),
	);

	let exec_res = exec::run_exec(target, &script, "edit", 90_000, true, false, false)?;

	// Clean up temporary blobs regardless of outcome
	for tok in uploaded_tokens {
		let blob_url = format!("{}/snapshot-blob/{}", target.address, tok);
		let _ = client_util::with_headers_timeout(client.delete(&blob_url), target, 5_000).send();
	}

	if !exec_res.ok {
		return Ok(json!({
			"ok": false,
			"name": manifest.name,
			"error": exec_res.error.unwrap_or_else(|| String::from("Studio restore execution failed")),
			"traceback": exec_res.traceback,
		}));
	}

	let ok = exec_res.result.get("ok").and_then(Value::as_bool).unwrap_or(false);
	Ok(json!({
		"ok": ok,
		"name": manifest.name,
		"directory": snap_dir.to_string_lossy(),
		"restoredPaths": exec_res.result.get("restoredPaths").cloned().unwrap_or_else(|| json!([])),
		"restoredInstances": exec_res.result.get("restoredInstances").and_then(Value::as_u64).unwrap_or(0),
		"errors": exec_res.result.get("errors").cloned().unwrap_or_else(|| json!([])),
	}))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn lists_snapshots_newest_first() {
		let root = std::env::temp_dir().join(format!("polaris_snap_test_{}", std::process::id()));
		let _ = fs::remove_dir_all(&root);
		fs::create_dir_all(root.join("snap_old")).unwrap();
		fs::create_dir_all(root.join("snap_new")).unwrap();

		let old_m = SnapshotManifest {
			name: "snap_old".into(),
			created_at: "2026-01-01T10:00:00+00:00".into(),
			place_id: Some(123),
			game_id: None,
			entries: vec![],
			skip_reasons: BTreeMap::new(),
		};
		let mut skip_reasons = BTreeMap::new();
		skip_reasons.insert(
			"ReplicatedStorage.Assets".into(),
			"Missing segment 'Assets' in ReplicatedStorage.Assets".into(),
		);
		let new_m = SnapshotManifest {
			name: "snap_new".into(),
			created_at: "2026-12-15T10:00:00+00:00".into(),
			place_id: Some(123),
			game_id: None,
			entries: vec![],
			skip_reasons,
		};
		fs::write(
			root.join("snap_old/manifest.json"),
			serde_json::to_string(&old_m).unwrap(),
		)
		.unwrap();
		fs::write(
			root.join("snap_new/manifest.json"),
			serde_json::to_string(&new_m).unwrap(),
		)
		.unwrap();

		let listed = run_snapshot_list(&root).unwrap();
		let arr = listed["snapshots"].as_array().unwrap();
		assert_eq!(arr.len(), 2);
		assert_eq!(arr[0]["name"], "snap_new");
		assert_eq!(resolve_snapshot_dir("latest", &root).unwrap(), root.join("snap_new"));

		let parsed_new: SnapshotManifest =
			serde_json::from_str(&fs::read_to_string(root.join("snap_new/manifest.json")).unwrap()).unwrap();
		assert_eq!(
			parsed_new
				.skip_reasons
				.get("ReplicatedStorage.Assets")
				.map(String::as_str),
			Some("Missing segment 'Assets' in ReplicatedStorage.Assets")
		);

		let _ = fs::remove_dir_all(&root);
	}
}
