use anyhow::{bail, Result};
use clap::Parser;
use colored::Colorize;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::{
	argon_error, argon_info,
	cli::Cli,
	config::Config,
	core::Core,
	ext::PathExt,
	luau_check::{self, LintWarning, SyntaxIssue},
	project::{self, Project},
};

/// Pre-validate Luau syntax for a file or an entire Polaris project offline
#[derive(Parser)]
pub struct Check {
	/// Project directory, project file, or single .luau/.lua file
	#[arg()]
	target: Option<PathBuf>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckReport {
	pub ok: bool,
	pub issue_count: usize,
	pub issues: Vec<SyntaxIssue>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub warnings: Vec<LintWarning>,
}

fn is_client_script_path(path: &std::path::Path) -> bool {
	let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
	name.ends_with(".client.luau") || name.ends_with(".client.lua")
}

impl Check {
	pub fn main(self) -> Result<()> {
		let report = run_check(self.target)?;

		if Cli::json() {
			println!("{}", serde_json::to_string_pretty(&report)?);
			if !report.ok {
				std::process::exit(1);
			}
			return Ok(());
		}

		if report.ok {
			argon_info!("Luau syntax check passed (0 issues).");
		} else {
			for issue in &report.issues {
				argon_error!(
					"{}:{}:{}: {}",
					issue.file.as_deref().unwrap_or("<script>"),
					issue.line,
					issue.column,
					issue.message
				);
			}
			std::process::exit(1);
		}

		Ok(())
	}
}

pub fn run_check(target: Option<PathBuf>) -> Result<CheckReport> {
	run_check_fast(target, false)
}

/// Validates a specific list of `.luau`/`.lua` files directly without building a full Core tree.
pub fn run_check_files(files: &[PathBuf]) -> Result<CheckReport> {
	let mut issues = Vec::new();
	let mut warnings = Vec::new();
	for path in files {
		let resolved = path.resolve().unwrap_or_else(|_| path.clone());
		if !resolved.exists() {
			issues.push(SyntaxIssue {
				file: Some(path.to_string_lossy().to_string()),
				line: 0,
				column: 0,
				message: String::from("File not found"),
			});
			continue;
		}
		let label = path.to_string_lossy().to_string();
		if let Ok(source) = std::fs::read_to_string(&resolved) {
			issues.extend(luau_check::validate_luau(&source, Some(&label)));
			warnings.extend(luau_check::lint_luau_source(
				&source,
				Some(&label),
				is_client_script_path(&resolved),
			));
		} else {
			issues.extend(luau_check::validate_luau_file(&resolved));
		}
	}
	Ok(CheckReport {
		ok: issues.is_empty(),
		issue_count: issues.len(),
		issues,
		warnings,
	})
}

/// Offline or daemon-accelerated syntax check. When `use_daemon` is true and a healthy
/// daemon is already serving the project, queries `/check` on the in-memory tree in ~2ms
/// (returning both syntax issues and Roblox lint warnings) instead of rebuilding from disk.
pub fn run_check_fast(target: Option<PathBuf>, use_daemon: bool) -> Result<CheckReport> {
	if let Some(ref path) = target {
		let resolved = path.resolve()?;
		if resolved.is_file()
			&& resolved
				.extension()
				.and_then(|e| e.to_str())
				.is_some_and(|e| e == "luau" || e == "lua")
		{
			let label = resolved.to_string_lossy().to_string();
			let issues = luau_check::validate_luau_file(&resolved);
			let warnings = std::fs::read_to_string(&resolved)
				.map(|s| luau_check::lint_luau_source(&s, Some(&label), is_client_script_path(&resolved)))
				.unwrap_or_default();
			return Ok(CheckReport {
				ok: issues.is_empty(),
				issue_count: issues.len(),
				issues,
				warnings,
			});
		}
	}

	let project_path = project::resolve(target.unwrap_or_default())?;
	Config::load_workspace(project_path.get_parent());

	if !project_path.exists() {
		bail!(
			"No project files found in {}",
			project_path.get_parent().to_string().bold()
		);
	}

	if use_daemon {
		if let Ok(target_session) = crate::cli::client_util::resolve_target(Some(&project_path), None, None, None) {
			let client = crate::cli::client_util::shared_client();
			if let Ok(resp) = crate::cli::client_util::with_headers_timeout(
				client.get(format!("{}/check", target_session.address)),
				&target_session,
				3000,
			)
			.send()
			{
				if resp.status().is_success() {
					if let Ok(report) = resp.json::<CheckReport>() {
						return Ok(report);
					}
				}
			}
			// Fallback for older daemons without `/check`
			if let Some(status) = crate::cli::client_util::fetch_daemon_status(&target_session) {
				if status.validate_luau {
					let issues = status.validation_errors;
					return Ok(CheckReport {
						ok: issues.is_empty(),
						issue_count: issues.len(),
						issues,
						warnings: Vec::new(),
					});
				}
			}
		}
	}

	let project = Project::load(&project_path)?;
	let core = Core::new(project, false)?;
	let issues = core.validate_project_luau();
	let warnings = core.lint_project_luau();

	Ok(CheckReport {
		ok: issues.is_empty(),
		issue_count: issues.len(),
		issues,
		warnings,
	})
}
