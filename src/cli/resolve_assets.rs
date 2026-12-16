use anyhow::Result;
use clap::Parser;
use serde_json::{json, Value};
use std::path::PathBuf;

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

		let parsed_ids: Vec<u64> = self.ids.iter().filter_map(|s| parse_id_arg(s)).collect();
		let val = run_resolve_assets(
			&target,
			self.path.as_deref(),
			&parsed_ids,
			self.fix,
			self.check_all,
			self.timeout.saturating_mul(1000),
		)?;
		let ok = val.get("ok").and_then(Value::as_bool).unwrap_or(false);

		if Cli::json() {
			println!("{}", serde_json::to_string_pretty(&val)?);
			if !ok {
				std::process::exit(1);
			}
			return Ok(());
		}

		if let Some(err) = val.get("error").and_then(Value::as_str) {
			argon_error!("resolve-assets failed: {err}");
			std::process::exit(1);
		}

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

				if ok {
					argon_info!("Resolved asset table:\n\n{table}");
				} else {
					argon_error!("Invalid Studio image/texture assets found before Play:\n\n{table}");
					std::process::exit(1);
				}
			}
		}

		if !ok {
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
}
