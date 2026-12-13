use anyhow::Result;
use clap::Parser;
use serde::Serialize;
use serde_json::Value;
use std::path::PathBuf;

use crate::{
	argon_error, argon_info,
	cli::{client_util, Cli},
	ext::PathExt,
};

/// Extract a specific instance subtree from connected Roblox Studio to .rbxmx or .rbxm
#[derive(Parser)]
pub struct PullInstance {
	/// Instance path inside Roblox Studio (e.g. game.StarterGui.OvergrownUI)
	#[arg()]
	instance_path: String,

	/// Output file path (.rbxmx or .rbxm)
	#[arg(short = 'o', long = "output")]
	output: PathBuf,

	/// Project path (for multi-project routing)
	#[arg(long)]
	project: Option<PathBuf>,

	/// Timeout in seconds waiting for Studio
	#[arg(short = 't', long, default_value_t = 30)]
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
struct PullInstancePayload {
	instance_path: String,
	output: PathBuf,
	timeout_ms: u64,
}

impl PullInstance {
	pub fn main(self) -> Result<()> {
		let output = self.output.resolve()?;
		let project_path = client_util::resolve_optional_project(self.project);
		let target = client_util::resolve_target(project_path.as_deref(), self.session, self.host, self.port)?;
		let timeout_ms = self.timeout.saturating_mul(1000).clamp(1000, 120_000);

		let value = run_pull_instance(&target, &self.instance_path, output, timeout_ms)?;
		let ok = value.get("ok").and_then(Value::as_bool).unwrap_or(false);

		if Cli::json() {
			println!("{}", serde_json::to_string_pretty(&value)?);
			if !ok {
				std::process::exit(1);
			}
			return Ok(());
		}

		if ok {
			argon_info!(
				"Pulled {} ({} instances) -> {}",
				value["instancePath"].as_str().unwrap_or(&self.instance_path),
				value["instanceCount"].as_u64().unwrap_or(0),
				value["output"].as_str().unwrap_or("-")
			);
		} else {
			argon_error!(
				"pull-instance failed: {}",
				value["error"].as_str().unwrap_or("unknown error")
			);
			std::process::exit(1);
		}

		Ok(())
	}
}

pub fn run_pull_instance(
	target: &client_util::TargetSession,
	instance_path: &str,
	output: PathBuf,
	timeout_ms: u64,
) -> Result<Value> {
	let client = client_util::shared_client();
	let resp = client_util::with_headers_timeout(
		client
			.post(format!("{}/pull-instance", target.address))
			.json(&PullInstancePayload {
				instance_path: instance_path.to_owned(),
				output,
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
