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

/// Inject a single .rbxmx or .rbxm instance file into connected Roblox Studio without touching the rest of the scene
#[derive(Parser)]
pub struct PushInstance {
	/// Input model/UI file path (.rbxmx or .rbxm)
	#[arg()]
	file: PathBuf,

	/// Target parent path in Studio (e.g. game.Workspace.Map or game.StarterGui)
	#[arg(short = 'p', long = "parent")]
	parent: String,

	/// Replace an existing child with the same name under parent (default: true)
	#[arg(long, default_value_t = true, num_args = 0..=1, default_missing_value = "true")]
	replace: bool,

	/// Optional name override for the inserted root instance
	#[arg(short = 'n', long)]
	name: Option<String>,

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
struct PushInstancePayload {
	file: PathBuf,
	parent: String,
	replace: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	name: Option<String>,
	timeout_ms: u64,
}

impl PushInstance {
	pub fn main(self) -> Result<()> {
		let file = self.file.resolve()?;
		let project_path = client_util::resolve_optional_project(self.project);
		let target = client_util::resolve_target(project_path.as_deref(), self.session, self.host, self.port)?;
		let timeout_ms = self.timeout.saturating_mul(1000).clamp(1000, 120_000);

		let value = run_push_instance(&target, file, &self.parent, self.replace, self.name, timeout_ms)?;
		let ok = value.get("ok").and_then(Value::as_bool).unwrap_or(false);

		if Cli::json() {
			println!("{}", serde_json::to_string_pretty(&value)?);
			if !ok {
				std::process::exit(1);
			}
			return Ok(());
		}

		if ok {
			let replaced_tag = if value["replaced"].as_bool().unwrap_or(false) {
				" (replaced existing)"
			} else {
				""
			};
			argon_info!(
				"Pushed {} ({} instances) -> {}{}",
				value["file"].as_str().unwrap_or("-"),
				value["instanceCount"].as_u64().unwrap_or(0),
				value["path"].as_str().unwrap_or(&self.parent),
				replaced_tag
			);
		} else {
			argon_error!(
				"push-instance failed: {}",
				value["error"].as_str().unwrap_or("unknown error")
			);
			std::process::exit(1);
		}

		Ok(())
	}
}

pub fn run_push_instance(
	target: &client_util::TargetSession,
	file: PathBuf,
	parent: &str,
	replace: bool,
	name: Option<String>,
	timeout_ms: u64,
) -> Result<Value> {
	let resolved = file.resolve().unwrap_or(file);
	let client = client_util::shared_client();
	let resp = client_util::with_headers_timeout(
		client
			.post(format!("{}/push-instance", target.address))
			.json(&PushInstancePayload {
				file: resolved,
				parent: parent.to_owned(),
				replace,
				name,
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
