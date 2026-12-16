use anyhow::{Context, Result};
use clap::Parser;
use serde_json::{json, Value};
use std::{
	collections::{HashMap, HashSet},
	fs,
	path::{Path, PathBuf},
};

use crate::{
	argon_error, argon_info, argon_warn,
	audit,
	cli::{client_util, Cli},
	logger::Table,
};

/// Validate and resolve DecalId -> ImageId on SurfaceAppearance, ImageLabel/ImageButton and textures via live Studio
#[derive(Parser)]
pub struct ResolveAssets {
	/// Optional asset IDs or rbxassetid:// URLs to resolve directly (omit to scan the connected Studio place)
	#[arg()]
	ids: Vec<String>,

	/// Resolve all DecalId -> ImageId entries from a JSON file (e.g. upload_images.mjs output)
	#[arg(long = "from-json")]
	from_json: Option<PathBuf>,

	/// Rewrite resolved ImageIds back into the `--from-json` file in-place
	#[arg(long)]
	write: bool,

	/// Studio instance subtree to scan (e.g. game.Workspace.ChairTemplate or game.StarterGui)
	#[arg(long)]
	path: Option<String>,

	/// Automatically replace DecalId with resolved ImageId in Studio (wrapped in Ctrl+Z undo history)
	#[arg(long)]
	fix: bool,

	/// Also check Sky, Shirt, Pants, Texture instances and report GetProductInfo errors
	#[arg(long = "check-all")]
	check_all: bool,

	/// Timeout in seconds waiting for Studio asset verification
	#[arg(short = 't', long, default_value_t = 30)]
	timeout: u64,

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

pub fn parse_id_arg(raw: &str) -> Option<u64> {
	let trimmed = raw.trim();
	if trimmed.is_empty() {
		return None;
	}
	if let Ok(id) = trimmed.parse::<u64>() {
		if id > 0 {
			return Some(id);
		}
		return None;
	}
	audit::parse_asset_id(trimmed).filter(|&id| id > 0)
}

fn is_non_asset_numeric_key(key: &str) -> bool {
	let low = key.to_ascii_lowercase();
	matches!(
		low.as_str(),
		"width"
			| "height"
			| "size"
			| "bytes"
			| "count"
			| "index"
			| "version"
			| "timestamp"
			| "createdat"
			| "updatedat"
			| "status"
			| "statuscode"
			| "port"
			| "retry"
			| "retries"
			| "assettypeid"
			| "x"
			| "y"
			| "z"
			| "r"
			| "g"
			| "b"
			| "a"
	)
}

/// Recursively collects Roblox asset IDs from arbitrary `upload_images.mjs` JSON shapes
/// (flat name->id maps, nested asset objects, or arrays of asset records).
pub fn collect_asset_ids_from_json(value: &Value, key_hint: Option<&str>, out: &mut Vec<u64>, seen: &mut HashSet<u64>) {
	match value {
		Value::String(s) => {
			let id = if s.contains("rbxassetid://") || s.contains("asset/?id=") || s.contains("rbxthumb://") {
				parse_id_arg(s)
			} else if key_hint.is_none_or(|k| !is_non_asset_numeric_key(k)) {
				// Pure numeric string >= 6 digits (Roblox asset IDs)
				let trimmed = s.trim();
				if trimmed.len() >= 6 && trimmed.bytes().all(|b| b.is_ascii_digit()) {
					trimmed.parse::<u64>().ok().filter(|&n| n > 0)
				} else {
					None
				}
			} else {
				None
			};
			if let Some(id) = id {
				if seen.insert(id) {
					out.push(id);
				}
			}
		}
		Value::Number(n) => {
			if key_hint.is_none_or(|k| !is_non_asset_numeric_key(k)) {
				if let Some(id) = n.as_u64() {
					// Avoid treating small metadata integers (e.g. 1..99999) as Roblox asset IDs
					if id >= 100_000 && seen.insert(id) {
						out.push(id);
					}
				}
			}
		}
		Value::Array(arr) => {
			for item in arr {
				collect_asset_ids_from_json(item, key_hint, out, seen);
			}
		}
		Value::Object(map) => {
			for (k, v) in map {
				collect_asset_ids_from_json(v, Some(k.as_str()), out, seen);
			}
		}
		_ => {}
	}
}

/// Recursively rewrites resolved DecalIds -> ImageIds inside a JSON document.
/// Preserves explicit `decalId` / `decalUrl` provenance fields and populates sibling
/// `imageId` / `imageUrl` fields when present.
pub fn rewrite_json_with_resolved(
	value: &mut Value,
	key_hint: Option<&str>,
	mapping: &HashMap<u64, (u64, String)>,
	updated: &mut usize,
) {
	match value {
		Value::String(s) => {
			let preserve = key_hint.is_some_and(|k| {
				let low = k.to_ascii_lowercase();
				low == "decalid" || low == "decalurl" || low == "decal_id" || low == "decal_url"
			});
			if preserve {
				return;
			}
			let has_url_prefix = s.contains("rbxassetid://") || s.contains("asset/?id=") || s.contains("rbxthumb://");
			let parsed = if has_url_prefix {
				parse_id_arg(s)
			} else if key_hint.is_none_or(|k| !is_non_asset_numeric_key(k)) {
				let trimmed = s.trim();
				if trimmed.len() >= 6 && trimmed.bytes().all(|b| b.is_ascii_digit()) {
					trimmed.parse::<u64>().ok()
				} else {
					None
				}
			} else {
				None
			};
			if let Some(old_id) = parsed {
				if let Some((new_id, new_url)) = mapping.get(&old_id) {
					if has_url_prefix {
						*s = new_url.clone();
					} else {
						*s = new_id.to_string();
					}
					*updated += 1;
				}
			}
		}
		Value::Number(n) => {
			let preserve = key_hint.is_some_and(|k| {
				let low = k.to_ascii_lowercase();
				low == "decalid" || low == "decal_id"
			});
			if preserve || key_hint.is_some_and(is_non_asset_numeric_key) {
				return;
			}
			if let Some(old_id) = n.as_u64() {
				if let Some((new_id, _)) = mapping.get(&old_id) {
					*value = json!(*new_id);
					*updated += 1;
				}
			}
		}
		Value::Array(arr) => {
			for item in arr {
				rewrite_json_with_resolved(item, key_hint, mapping, updated);
			}
		}
		Value::Object(map) => {
			// Check if this object carries a decalId / decalUrl so we can also sync sibling imageId/imageUrl
			let decal_id_in_obj = map
				.get("decalId")
				.or_else(|| map.get("decal_id"))
				.or_else(|| map.get("decalUrl"))
				.or_else(|| map.get("decal_url"))
				.and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(parse_id_arg)));

			for (k, v) in map.iter_mut() {
				rewrite_json_with_resolved(v, Some(k.as_str()), mapping, updated);
			}

			if let Some(did) = decal_id_in_obj {
				if let Some((img_id, img_url)) = mapping.get(&did) {
					if let Some(slot) = map.get_mut("imageId") {
						let already = slot.as_u64() == Some(*img_id)
							|| slot.as_str().and_then(parse_id_arg) == Some(*img_id);
						if !already {
							*slot = if slot.is_string() {
								json!(img_id.to_string())
							} else {
								json!(*img_id)
							};
							*updated += 1;
						}
					} else {
						map.insert("imageId".into(), json!(*img_id));
						*updated += 1;
					}
					if let Some(slot) = map.get_mut("imageUrl") {
						if slot.as_str() != Some(img_url.as_str()) {
							*slot = json!(img_url);
							*updated += 1;
						}
					} else if map.contains_key("decalUrl") || map.contains_key("url") {
						map.insert("imageUrl".into(), json!(img_url));
						*updated += 1;
					}
				}
			}
		}
		_ => {}
	}
}

pub fn run_resolve_assets_from_json(
	target: &client_util::TargetSession,
	json_path: &Path,
	write_back: bool,
	timeout_ms: u64,
) -> Result<Value> {
	let raw_text = fs::read_to_string(json_path)
		.with_context(|| format!("Failed to read JSON file {}", json_path.display()))?;
	let mut doc: Value = serde_json::from_str(&raw_text)
		.with_context(|| format!("Failed to parse JSON file {}", json_path.display()))?;

	let mut ids = Vec::new();
	let mut seen = HashSet::new();
	collect_asset_ids_from_json(&doc, None, &mut ids, &mut seen);

	let mut all_resolved_ids: Vec<Value> = Vec::new();
	let mut all_resolved_images: Vec<Value> = Vec::new();
	let mut mapping: HashMap<u64, (u64, String)> = HashMap::new();

	for chunk in ids.chunks(80) {
		let res = run_resolve_assets(target, None, chunk, false, false, timeout_ms)?;
		let exec_ok = res.get("ok").and_then(Value::as_bool).unwrap_or(false) && res.get("error").is_none();
		if !exec_ok {
			return Ok(res);
		}
		if let Some(arr) = res.get("resolvedIds").and_then(Value::as_array) {
			for item in arr {
				if let (Some(old_id), Some(img_id)) = (
					item.get("assetId").and_then(Value::as_u64),
					item.get("resolvedImageId").and_then(Value::as_u64),
				) {
					let img_url = item
						.get("resolvedImageUrl")
						.and_then(Value::as_str)
						.map(str::to_owned)
						.unwrap_or_else(|| format!("rbxassetid://{img_id}"));
					mapping.insert(old_id, (img_id, img_url));
				}
				all_resolved_ids.push(item.clone());
			}
		}
		if let Some(arr) = res.get("resolvedImages").and_then(Value::as_array) {
			all_resolved_images.extend(arr.iter().cloned());
		}
	}

	let mut updated_fields = 0usize;
	let mut written = false;
	if write_back && !mapping.is_empty() {
		rewrite_json_with_resolved(&mut doc, None, &mapping, &mut updated_fields);
		if updated_fields > 0 {
			fs::write(json_path, serde_json::to_string_pretty(&doc)? + "\n")
				.with_context(|| format!("Failed to write {}", json_path.display()))?;
			written = true;
		}
	}

	let replacements: Vec<Value> = mapping
		.iter()
		.map(|(decal_id, (image_id, image_url))| {
			json!({
				"decalId": decal_id,
				"decalUrl": format!("rbxassetid://{decal_id}"),
				"imageId": image_id,
				"imageUrl": image_url,
			})
		})
		.collect();

	Ok(json!({
		"ok": true,
		"clean": mapping.is_empty() || written,
		"file": json_path.to_string_lossy(),
		"written": written,
		"updatedFields": updated_fields,
		"uniqueAssetCount": ids.len(),
		"decalCount": mapping.len(),
		"mismatchCount": 0,
		"fixedCount": if written { mapping.len() } else { 0 },
		"replacements": replacements,
		"resolvedImages": all_resolved_images,
		"resolvedIds": all_resolved_ids,
	}))
}

pub fn run_resolve_assets(
	target: &client_util::TargetSession,
	path: Option<&str>,
	ids: &[u64],
	fix: bool,
	check_all: bool,
	timeout_ms: u64,
) -> Result<Value> {
	let client = client_util::shared_client();
	let mut payload = json!({
		"ids": ids,
		"fix": fix,
		"checkAll": check_all,
		"mode": "edit",
		"timeoutMs": timeout_ms.clamp(2000, 120_000),
	});
	if let Some(p) = path {
		if !p.trim().is_empty() {
			payload["path"] = json!(p);
		}
	}

	let resp = client_util::with_headers_timeout(
		client.post(format!("{}/resolve-assets", target.address)).json(&payload),
		target,
		timeout_ms.clamp(2000, 120_000) + 3000,
	)
	.send()?;

	let status = resp.status();
	let val: Value = resp.json()?;
	if !status.is_success() && val.get("ok").and_then(Value::as_bool) != Some(false) {
		anyhow::bail!("Studio /resolve-assets returned HTTP {status}");
	}
	Ok(val)
}

impl ResolveAssets {
	pub fn main(self) -> Result<()> {
		let project_path = client_util::resolve_optional_project(self.project);
		let target = client_util::resolve_target(project_path.as_deref(), self.session, self.host, self.port)?;

		let val = if let Some(ref json_path) = self.from_json {
			run_resolve_assets_from_json(&target, json_path, self.write, self.timeout.saturating_mul(1000))?
		} else {
			let parsed_ids: Vec<u64> = self.ids.iter().filter_map(|s| parse_id_arg(s)).collect();
			run_resolve_assets(
				&target,
				self.path.as_deref(),
				&parsed_ids,
				self.fix,
				self.check_all,
				self.timeout.saturating_mul(1000),
			)?
		};
		let exec_ok = val.get("ok").and_then(Value::as_bool).unwrap_or(false)
			&& val.get("error").is_none()
			&& val.get("errorCode").is_none();

		if Cli::json() {
			println!("{}", serde_json::to_string_pretty(&val)?);
			if !exec_ok {
				std::process::exit(1);
			}
			return Ok(());
		}

		if let Some(err) = val.get("error").and_then(Value::as_str) {
			argon_error!("resolve-assets failed: {err}");
			std::process::exit(1);
		}

		if let Some(file_str) = val.get("file").and_then(Value::as_str) {
			let unique_cnt = val.get("uniqueAssetCount").and_then(Value::as_u64).unwrap_or(0);
			let decals = val.get("decalCount").and_then(Value::as_u64).unwrap_or(0);
			let updated = val.get("updatedFields").and_then(Value::as_u64).unwrap_or(0);
			let written = val.get("written").and_then(Value::as_bool).unwrap_or(false);
			argon_info!(
				"JSON asset batch ({file_str}): {unique_cnt} unique IDs, {decals} DecalId(s) resolved{}",
				if written {
					format!(", wrote {updated} field(s) in-place")
				} else {
					String::new()
				}
			);
		} else {
			let scanned_inst = val.get("scannedInstances").and_then(Value::as_u64).unwrap_or(0);
			let scanned_refs = val.get("scannedReferences").and_then(Value::as_u64).unwrap_or(0);
			let unique_cnt = val.get("uniqueAssetCount").and_then(Value::as_u64).unwrap_or(0);
			let decals = val.get("decalCount").and_then(Value::as_u64).unwrap_or(0);
			let mismatches = val.get("mismatchCount").and_then(Value::as_u64).unwrap_or(0);
			let fixed = val.get("fixedCount").and_then(Value::as_u64).unwrap_or(0);

			argon_info!(
				"Studio assets scanned: {} instances, {} refs, {} unique IDs ({} DecalId mismatches, {} type mismatches, {} fixed)",
				scanned_inst,
				scanned_refs,
				unique_cnt,
				decals,
				mismatches,
				fixed
			);
		}

		if let Some(resolved_ids) = val.get("resolvedIds").and_then(Value::as_array) {
			if !resolved_ids.is_empty() {
				for item in resolved_ids {
					let asset_url = item.get("assetUrl").and_then(Value::as_str).unwrap_or("?");
					let type_name = item.get("assetTypeName").and_then(Value::as_str).unwrap_or("Unknown");
					if let Some(img_url) = item.get("resolvedImageUrl").and_then(Value::as_str) {
						argon_info!("  {asset_url} ({type_name}) -> {img_url}");
					} else if let Some(err) = item.get("error").and_then(Value::as_str) {
						argon_warn!("  {asset_url}: {err}");
					} else {
						argon_info!("  {asset_url} ({type_name}) [already valid / non-decal]");
					}
				}
			}
		}

		if let Some(issues) = val.get("issues").and_then(Value::as_array) {
			if !issues.is_empty() {
				let mut table = Table::new();
				table.set_header(vec!["Severity", "Kind", "Location", "Current", "Resolution"]);

				for issue in issues {
					let sev = issue.get("severity").and_then(Value::as_str).unwrap_or("error");
					let kind = issue.get("kind").and_then(Value::as_str).unwrap_or("?");
					let path = issue.get("path").and_then(Value::as_str).unwrap_or("?");
					let prop = issue.get("property").and_then(Value::as_str).unwrap_or("?");
					let cur = issue.get("assetUrl").and_then(Value::as_str).unwrap_or("?");
					let res = if issue.get("fixed").and_then(Value::as_bool) == Some(true) {
						format!(
							"FIXED -> {}",
							issue.get("resolvedImageUrl").and_then(Value::as_str).unwrap_or("?")
						)
					} else if let Some(img) = issue.get("resolvedImageUrl").and_then(Value::as_str) {
						format!("use {img}")
					} else {
						issue
							.get("message")
							.and_then(Value::as_str)
							.unwrap_or("")
							.to_owned()
					};
					table.add_row(vec![
						sev.to_owned(),
						kind.to_owned(),
						format!("{path}.{prop}"),
						cur.to_owned(),
						res,
					]);
				}

				let clean = val.get("clean").and_then(Value::as_bool).unwrap_or(false);
				if clean {
					argon_info!("Resolved asset table:\n\n{table}");
				} else {
					argon_warn!("Studio asset mismatches found (run with `--fix` to patch):\n\n{table}");
				}
			}
		}

		if !exec_ok {
			std::process::exit(1);
		}

		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn parses_plain_and_url_asset_ids() {
		assert_eq!(parse_id_arg("123456"), Some(123456));
		assert_eq!(parse_id_arg("rbxassetid://987654"), Some(987654));
		assert_eq!(parse_id_arg("http://www.roblox.com/asset/?id=555111"), Some(555111));
		assert_eq!(parse_id_arg("0"), None);
		assert_eq!(parse_id_arg(""), None);
	}

	#[test]
	fn collects_and_rewrites_json_asset_ids() {
		let mut doc = json!({
			"wood_albedo": "rbxassetid://1111111",
			"stone_normal": 2222222,
			"nested": {
				"decalId": 3333333,
				"url": "rbxassetid://3333333",
				"width": 1024
			}
		});
		let mut ids = Vec::new();
		let mut seen = HashSet::new();
		collect_asset_ids_from_json(&doc, None, &mut ids, &mut seen);
		assert_eq!(ids, vec![1111111, 2222222, 3333333]);

		let mut map = HashMap::new();
		map.insert(1111111, (9111111, String::from("rbxassetid://9111111")));
		map.insert(2222222, (9222222, String::from("rbxassetid://9222222")));
		map.insert(3333333, (9333333, String::from("rbxassetid://9333333")));

		let mut updated = 0;
		rewrite_json_with_resolved(&mut doc, None, &map, &mut updated);
		assert_eq!(doc["wood_albedo"], "rbxassetid://9111111");
		assert_eq!(doc["stone_normal"], 9222222);
		assert_eq!(doc["nested"]["decalId"], 3333333);
		assert_eq!(doc["nested"]["url"], "rbxassetid://9333333");
		assert_eq!(doc["nested"]["imageId"], 9333333);
		assert_eq!(doc["nested"]["imageUrl"], "rbxassetid://9333333");
		assert_eq!(doc["nested"]["width"], 1024);
		assert!(updated >= 4);
	}
}
