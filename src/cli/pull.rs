use anyhow::Result;
use clap::Parser;
use serde::Serialize;
use serde_json::Value;
use std::path::PathBuf;

use crate::{
	argon_error, argon_info,
	cli::{client_util, Cli},
};

/// One-shot pull of changes from Roblox Studio back to local disk
#[derive(Parser)]
pub struct Pull {
	/// Project path
	#[arg()]
	project: Option<PathBuf>,

	/// Project path (alias for positional `<PROJECT>`)
	#[arg(long = "project", value_name = "PATH", conflicts_with = "project")]
	project_flag: Option<PathBuf>,

	/// Pull directly from the live Roblox Studio session (default)
	#[arg(long)]
	studio: bool,

	/// Only pull Luau scripts
	#[arg(long)]
	scripts_only: bool,

	/// Preview what would be pulled without modifying disk
	#[arg(long)]
	dry_run: bool,

	/// Timeout in seconds waiting for Studio
	#[arg(short = 't', long, default_value_t = 20)]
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

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PullPayload {
	#[serde(skip_serializing_if = "Option::is_none")]
	scripts_only: Option<bool>,
	dry_run: bool,
	timeout_ms: u64,
}

impl Pull {
	pub fn main(self) -> Result<()> {
		let _ = self.studio;
		let project_path = client_util::resolve_optional_project(self.project.or(self.project_flag));
		let target = client_util::resolve_target(project_path.as_deref(), self.session, self.host, self.port)?;
		let timeout_ms = self.timeout.saturating_mul(1000).clamp(1000, 120_000);

		let value = run_pull(&target, self.scripts_only.then_some(true), self.dry_run, timeout_ms)?;

		let ok = value.get("ok").and_then(Value::as_bool).unwrap_or(false);

		if Cli::json() {
			println!("{}", serde_json::to_string_pretty(&value)?);
			if !ok {
				std::process::exit(1);
			}
			return Ok(());
		}

		if ok {
			let additions = value["additions"].as_u64().unwrap_or(0);
			let updates = value["updates"].as_u64().unwrap_or(0);
			let removals = value["removals"].as_u64().unwrap_or(0);
			let files_written = value["filesWritten"].as_u64().unwrap_or(0);

			if self.dry_run {
				argon_info!("Dry-run pull from Studio: +{additions} ~{updates} -{removals}");
			} else {
				argon_info!("Pulled from Studio: +{additions} ~{updates} -{removals} ({files_written} files written)");
			}
		} else {
			argon_error!("Pull failed: {}", value["error"].as_str().unwrap_or("unknown error"));
			std::process::exit(1);
		}

		Ok(())
	}
}

pub fn run_pull(
	target: &client_util::TargetSession,
	scripts_only: Option<bool>,
	dry_run: bool,
	timeout_ms: u64,
) -> Result<Value> {
	let client = client_util::shared_client();
	let resp = client_util::with_headers_timeout(
		client.post(format!("{}/pull", target.address)).json(&PullPayload {
			scripts_only,
			dry_run,
			timeout_ms,
		}),
		target,
		timeout_ms + 5000,
	)
	.send()?;

	let text = resp.text()?;
	Ok(serde_json::from_str(&text).unwrap_or_else(|_| {
		serde_json::json!({
			"ok": false,
			"error": text,
		})
	}))
}
