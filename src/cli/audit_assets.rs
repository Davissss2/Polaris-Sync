use anyhow::{bail, Result};
use clap::Parser;
use colored::Colorize;
use std::path::PathBuf;

use crate::{
	argon_error, argon_info, argon_warn,
	audit::{self, AssetIssue, AuditReport, ResolvedImage, StudioAssetCheck},
	cli::{client_util, exec, resolve_assets, Cli},
	config::Config,
	core::Core,
	ext::PathExt,
	logger::Table,
	project::{self, Project},
};

/// Audit SoundId, MeshId, ColorMap, TextureId, Image and script asset references
#[derive(Parser)]
pub struct AuditAssets {
	/// Project path
	#[arg()]
	project: Option<PathBuf>,

	/// Also verify asset accessibility/permissions and Sound.TimeLength > 0.05 live in connected Roblox Studio
	#[arg(long)]
	studio: bool,

	/// Batch-resolve DecalId -> real ImageId (via Studio GetObjects when --studio is set, or Roblox AssetDelivery HTTP)
	#[arg(long)]
	resolve_images: bool,

	/// Timeout in seconds when verifying assets inside Studio
	#[arg(short = 't', long, default_value_t = 30)]
	timeout: u64,

	/// Session identifier (used with --studio)
	#[arg(short = 's', long)]
	session: Option<String>,

	/// Server host name (used with --studio)
	#[arg(short = 'H', long)]
	host: Option<String>,

	/// Server port (used with --studio)
	#[arg(short = 'P', long)]
	port: Option<u16>,
}

impl AuditAssets {
	pub fn main(self) -> Result<()> {
		let report = run_audit(
			self.project,
			self.studio,
			self.resolve_images,
			self.timeout.saturating_mul(1000),
			self.session,
			self.host,
			self.port,
		)?;

		if Cli::json() {
			println!("{}", serde_json::to_string_pretty(&report)?);
			if !report.ok {
				std::process::exit(1);
			}
			return Ok(());
		}

		argon_info!(
			"Audited {} asset references ({} unique IDs): {} errors, {} warnings",
			report.total_references,
			report.unique_asset_ids.len(),
			report.error_count,
			report.warning_count
		);

		if !report.issues.is_empty() {
			let mut table = Table::new();
			table.set_header(vec!["Severity", "Kind", "Asset", "Location", "Message"]);

			for issue in &report.issues {
				let location = match (&issue.file, issue.line) {
					(Some(f), Some(l)) => format!("{f}:{l}"),
					_ => format!("{}.{}", issue.instance_path, issue.property),
				};
				table.add_row(vec![
					issue.severity.clone(),
					issue.kind.clone(),
					issue.asset_url.clone(),
					location,
					issue.message.clone(),
				]);
			}

			if report.error_count > 0 {
				argon_error!("Asset issues found:\n\n{table}");
				std::process::exit(1);
			} else {
				argon_warn!("Asset warnings found:\n\n{table}");
			}
		}

		if !report.resolved_images.is_empty() {
			argon_info!("Resolved {} DecalId -> ImageId mappings:", report.resolved_images.len());
			for r in &report.resolved_images {
				argon_info!("  {} -> {} ({})", r.decal_url, r.image_url, r.source);
			}
		}

		Ok(())
	}
}

fn merge_live_studio_resolve_assets(report: &mut AuditReport, val: &serde_json::Value) {
	let mut existing_decals: std::collections::BTreeSet<u64> =
		report.resolved_images.iter().map(|r| r.decal_id).collect();
	if let Some(resolved) = val.get("resolvedImages").and_then(serde_json::Value::as_array) {
		for item in resolved {
			let Some(decal_id) = item.get("decalId").and_then(serde_json::Value::as_u64) else {
				continue;
			};
			let Some(image_id) = item.get("imageId").and_then(serde_json::Value::as_u64) else {
				continue;
			};
			if existing_decals.insert(decal_id) {
				report.resolved_images.push(ResolvedImage {
					decal_id,
					image_id,
					decal_url: item
						.get("decalUrl")
						.and_then(serde_json::Value::as_str)
						.map(str::to_owned)
						.unwrap_or_else(|| format!("rbxassetid://{decal_id}")),
					image_url: item
						.get("imageUrl")
						.and_then(serde_json::Value::as_str)
						.map(str::to_owned)
						.unwrap_or_else(|| format!("rbxassetid://{image_id}")),
					source: String::from("studio"),
				});
			}
		}
	}

	let mut existing_issue_keys: std::collections::HashSet<(String, String, String)> = report
		.issues
		.iter()
		.map(|i| (i.kind.clone(), i.instance_path.clone(), i.property.clone()))
		.collect();

	if let Some(issues) = val.get("issues").and_then(serde_json::Value::as_array) {
		for item in issues {
			let kind = item
				.get("kind")
				.and_then(serde_json::Value::as_str)
				.unwrap_or("decal_instead_of_image")
				.to_owned();
			let path = item
				.get("path")
				.and_then(serde_json::Value::as_str)
				.unwrap_or("?")
				.to_owned();
			let prop = item
				.get("property")
				.and_then(serde_json::Value::as_str)
				.unwrap_or("?")
				.to_owned();
			if !existing_issue_keys.insert((kind.clone(), path.clone(), prop.clone())) {
				continue;
			}
			report.issues.push(AssetIssue {
				severity: item
					.get("severity")
					.and_then(serde_json::Value::as_str)
					.unwrap_or("error")
					.to_owned(),
				kind,
				asset_url: item
					.get("assetUrl")
					.and_then(serde_json::Value::as_str)
					.unwrap_or("")
					.to_owned(),
				asset_id: item.get("assetId").and_then(serde_json::Value::as_u64),
				instance_path: path,
				property: prop,
				file: None,
				line: None,
				message: item
					.get("message")
					.and_then(serde_json::Value::as_str)
					.unwrap_or("Invalid Studio asset type")
					.to_owned(),
			});
		}
	}

	report.issue_count = report.issues.len();
	report.error_count = report.issues.iter().filter(|i| i.severity == "error").count();
	report.warning_count = report.issues.iter().filter(|i| i.severity == "warning").count();
	report.ok = report.error_count == 0;
}

pub fn run_audit(
	project_arg: Option<PathBuf>,
	check_studio: bool,
	resolve_images: bool,
	timeout_ms: u64,
	session: Option<String>,
	host: Option<String>,
	port: Option<u16>,
) -> Result<AuditReport> {
	let project_path = project::resolve(project_arg.unwrap_or_default()).ok();
	let has_local_project = project_path.as_ref().is_some_and(|p| p.exists());

	let mut report = if let Some(ref p) = project_path.as_ref().filter(|p| p.exists()) {
		Config::load_workspace(p.get_parent());
		let project = Project::load(p)?;
		let core = Core::new(project, false)?;
		let tree = core.tree();
		audit::audit_tree(&tree)
	} else if check_studio {
		AuditReport {
			ok: true,
			total_references: 0,
			unique_asset_ids: Vec::new(),
			issue_count: 0,
			error_count: 0,
			warning_count: 0,
			issues: Vec::new(),
			references: Vec::new(),
			studio_checks: Vec::new(),
			resolved_images: Vec::new(),
		}
	} else {
		let missing_dir = project_path
			.as_ref()
			.map(|p| p.get_parent().to_string())
			.unwrap_or_else(|| String::from("."));
		bail!("No project files found in {}", missing_dir.bold());
	};

	if check_studio {
		let target = client_util::resolve_target(
			if has_local_project {
				project_path.as_deref()
			} else {
				None
			},
			session,
			host,
			port,
		)?;

		// Native Studio scan (no loadstring!): catches Studio-only SurfaceAppearance / ImageLabel
		// DecalId mismatches (e.g. ChairTemplate in --scripts-only repos) before Play.
		if let Ok(live_val) = resolve_assets::run_resolve_assets(&target, None, &[], false, false, timeout_ms) {
			if live_val.get("error").is_none() {
				merge_live_studio_resolve_assets(&mut report, &live_val);
			}
		}

		// Also run disk-asset Sound.TimeLength + preload verification when local assets exist
		if !report.unique_asset_ids.is_empty() {
			let sound_ids = audit::collect_sound_asset_ids(&report);
			let snippet = audit::build_studio_audit_luau(&report.unique_asset_ids, &sound_ids, resolve_images);
			if let Ok(exec_res) = exec::run_exec(&target, &snippet, "edit", timeout_ms, true, false, false) {
				if exec_res.ok {
					if let Ok(checks) = serde_json::from_value::<Vec<StudioAssetCheck>>(exec_res.result) {
						audit::merge_studio_checks(&mut report, checks);
					}
				}
			}
		}
	} else if resolve_images && !report.unique_asset_ids.is_empty() {
		let img_candidates = audit::collect_image_asset_ids(&report);
		let resolved = audit::resolve_decals_http(&img_candidates);
		if !resolved.is_empty() {
			audit::merge_resolved_images(&mut report, resolved);
		}
	}

	Ok(report)
}
