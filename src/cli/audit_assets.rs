use anyhow::{bail, Result};
use clap::Parser;
use colored::Colorize;
use std::path::PathBuf;

use crate::{
	argon_error, argon_info, argon_warn,
	audit::{self, AuditReport, StudioAssetCheck},
	cli::{client_util, exec, Cli},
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

pub fn run_audit(
	project_arg: Option<PathBuf>,
	check_studio: bool,
	resolve_images: bool,
	timeout_ms: u64,
	session: Option<String>,
	host: Option<String>,
	port: Option<u16>,
) -> Result<AuditReport> {
	let project_path = project::resolve(project_arg.unwrap_or_default())?;
	Config::load_workspace(project_path.get_parent());

	if !project_path.exists() {
		bail!(
			"No project files found in {}",
			project_path.get_parent().to_string().bold()
		);
	}

	let project = Project::load(&project_path)?;
	let core = Core::new(project, false)?;
	let mut report = {
		let tree = core.tree();
		audit::audit_tree(&tree)
	};

	if check_studio && !report.unique_asset_ids.is_empty() {
		let target = client_util::resolve_target(Some(&project_path), session, host, port)?;
		let sound_ids = audit::collect_sound_asset_ids(&report);
		let snippet = audit::build_studio_audit_luau(&report.unique_asset_ids, &sound_ids, resolve_images);
		let exec_res = exec::run_exec(&target, &snippet, "edit", timeout_ms, true, false, false)?;

		if !exec_res.ok {
			bail!(
				"Studio asset verification failed: {}",
				exec_res.error.unwrap_or_else(|| String::from("unknown error"))
			);
		}

		if let Ok(checks) = serde_json::from_value::<Vec<StudioAssetCheck>>(exec_res.result) {
			audit::merge_studio_checks(&mut report, checks);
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
