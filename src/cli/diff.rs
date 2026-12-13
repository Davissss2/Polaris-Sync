use anyhow::Result;
use clap::Parser;
use serde::Serialize;
use serde_json::Value;
use std::path::PathBuf;

use crate::{
	argon_error, argon_info,
	cli::{client_util, Cli},
	logger::Table,
};

/// Show live diff between local disk project and connected Roblox Studio place
#[derive(Parser)]
pub struct Diff {
	/// Project path
	#[arg()]
	project: Option<PathBuf>,

	/// Compare against the live Roblox Studio session (default)
	#[arg(long)]
	studio: bool,

	/// Only compare Luau scripts
	#[arg(long)]
	scripts_only: bool,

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
struct DiffPayload {
	#[serde(skip_serializing_if = "Option::is_none")]
	scripts_only: Option<bool>,
	timeout_ms: u64,
}

impl Diff {
	pub fn main(self) -> Result<()> {
		let _ = self.studio;
		let project_path = client_util::resolve_optional_project(self.project);
		let target = client_util::resolve_target(project_path.as_deref(), self.session, self.host, self.port)?;
		let timeout_ms = self.timeout.saturating_mul(1000).clamp(1000, 120_000);

		let value = run_diff(&target, self.scripts_only.then_some(true), timeout_ms)?;
		let ok = value.get("ok").and_then(Value::as_bool).unwrap_or(false);

		if Cli::json() {
			println!("{}", serde_json::to_string_pretty(&value)?);
			if !ok {
				std::process::exit(1);
			}
			return Ok(());
		}

		if !ok {
			argon_error!("Diff failed: {}", value["error"].as_str().unwrap_or("unknown error"));
			std::process::exit(1);
		}

		let mut table = Table::new();
		table.set_header(vec!["Kind", "Class", "Path", "Details"]);

		let mut count = 0usize;
		for (label, key) in [("ADD", "additions"), ("UPDATE", "updates"), ("REMOVE", "removals")] {
			if let Some(items) = value.get(key).and_then(Value::as_array) {
				for item in items {
					count += 1;
					let props = item
						.get("properties")
						.and_then(Value::as_array)
						.map(|arr| arr.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "))
						.unwrap_or_default();
					table.add_row(vec![
						String::from(label),
						item["className"].as_str().unwrap_or("-").to_owned(),
						item["path"]
							.as_str()
							.unwrap_or(item["name"].as_str().unwrap_or("-"))
							.to_owned(),
						props,
					]);
				}
			}
		}

		if count == 0 {
			argon_info!("Disk and Studio are in sync (0 differences).");
		} else {
			argon_info!("Disk <-> Studio differences ({count}):\n\n{table}");
		}

		Ok(())
	}
}

pub fn run_diff(target: &client_util::TargetSession, scripts_only: Option<bool>, timeout_ms: u64) -> Result<Value> {
	let client = client_util::shared_client();
	let resp = client_util::with_headers_timeout(
		client.post(format!("{}/diff", target.address)).json(&DiffPayload {
			scripts_only,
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
