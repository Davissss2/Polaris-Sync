use anyhow::{bail, Result};
use clap::Parser;
use colored::Colorize;
use serde::Serialize;
use std::path::PathBuf;

use crate::{
	argon_error, argon_info,
	cli::Cli,
	config::Config,
	core::Core,
	ext::PathExt,
	luau_check::{self, SyntaxIssue},
	project::{self, Project},
};

/// Pre-validate Luau syntax for a file or an entire Polaris project offline
#[derive(Parser)]
pub struct Check {
	/// Project directory, project file, or single .luau/.lua file
	#[arg()]
	target: Option<PathBuf>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckReport {
	pub ok: bool,
	pub issue_count: usize,
	pub issues: Vec<SyntaxIssue>,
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
	if let Some(ref path) = target {
		let resolved = path.resolve()?;
		if resolved.is_file()
			&& resolved
				.extension()
				.and_then(|e| e.to_str())
				.is_some_and(|e| e == "luau" || e == "lua")
		{
			let issues = luau_check::validate_luau_file(&resolved);
			return Ok(CheckReport {
				ok: issues.is_empty(),
				issue_count: issues.len(),
				issues,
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

	let project = Project::load(&project_path)?;
	let core = Core::new(project, false)?;
	let issues = core.validate_project_luau();

	Ok(CheckReport {
		ok: issues.is_empty(),
		issue_count: issues.len(),
		issues,
	})
}
