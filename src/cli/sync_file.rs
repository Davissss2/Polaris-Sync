use anyhow::Result;
use clap::{Parser, ValueEnum};
use serde::Serialize;
use serde_json::Value;
use std::path::PathBuf;

use crate::{
	argon_error, argon_info,
	cli::{client_util, Cli},
	ext::PathExt,
};

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum SyncDirection {
	Push,
	Pull,
	Auto,
}

impl SyncDirection {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Push => "push",
			Self::Pull => "pull",
			Self::Auto => "auto",
		}
	}
}

/// Atomically sync a single file with SHA-256 checksum & drift detection
#[derive(Parser)]
pub struct SyncFile {
	/// File path to synchronize
	#[arg()]
	file: PathBuf,

	/// Sync direction: push (disk -> Studio), pull (Studio -> disk), or auto (3-way safe)
	#[arg(short = 'd', long, value_enum, default_value_t = SyncDirection::Push)]
	direction: SyncDirection,

	/// Expected SHA-256 checksum of the file on disk (fails with conflict if drifted)
	#[arg(long)]
	expected_hash: Option<String>,

	/// Override drift conflict checks
	#[arg(short = 'f', long)]
	force: bool,

	/// Abort push if Studio copy drifted since baseline (default: on)
	#[arg(
		long = "fail-on-remote-drift",
		default_value_t = true,
		num_args = 0..=1,
		default_missing_value = "true",
		require_equals = true
	)]
	fail_on_remote_drift: bool,

	/// Opt out of remote Studio drift protection and overwrite Studio with local disk
	#[arg(long = "force-overwrite")]
	force_overwrite: bool,

	/// Skip Luau syntax pre-validation
	#[arg(long, alias = "no-check")]
	no_validate: bool,

	/// Timeout in seconds waiting for Studio
	#[arg(short = 't', long, default_value_t = 15)]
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

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SyncFilePayload {
	path: PathBuf,
	direction: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	expected_hash: Option<String>,
	force: bool,
	fail_on_remote_drift: bool,
	force_overwrite: bool,
	validate: bool,
	timeout_ms: u64,
}

impl SyncFile {
	pub fn main(self) -> Result<()> {
		let file_path = self.file.resolve()?;
		let inferred_project = self.project.or_else(|| {
			let mut cur = file_path.parent();
			while let Some(dir) = cur {
				let candidate = dir.join("default.project.json");
				if candidate.is_file() {
					return Some(candidate);
				}
				cur = dir.parent();
			}
			None
		});
		let project_path = client_util::resolve_optional_project(inferred_project);
		let target = client_util::resolve_target(project_path.as_deref(), self.session, self.host, self.port)?;
		let timeout_ms = self.timeout.saturating_mul(1000).clamp(1000, 120_000);

		let value = run_sync_file_with_drift(
			&target,
			file_path,
			self.direction.as_str(),
			self.expected_hash,
			self.force,
			self.fail_on_remote_drift,
			self.force_overwrite,
			!self.no_validate,
			timeout_ms,
		)?;

		let ok = value.get("ok").and_then(Value::as_bool).unwrap_or(false);

		if Cli::json() {
			println!("{}", serde_json::to_string_pretty(&value)?);
			if !ok {
				std::process::exit(1);
			}
			return Ok(());
		}

		if ok {
			let dir = value["direction"].as_str().unwrap_or("push");
			let changed = value["changed"].as_bool().unwrap_or(false);
			let hash = value["diskHash"].as_str().unwrap_or("-");
			if changed {
				argon_info!(
					"Synced file ({dir}): {} [sha256: {}]",
					value["path"].as_str().unwrap_or("-"),
					&hash[..hash.len().min(12)]
				);
			} else {
				argon_info!(
					"Already in sync: {} [sha256: {}]",
					value["path"].as_str().unwrap_or("-"),
					&hash[..hash.len().min(12)]
				);
			}
		} else {
			let err = value["error"].as_str().unwrap_or("sync-file failed");
			argon_error!("sync-file failed: {err}");
			std::process::exit(1);
		}

		Ok(())
	}
}

#[allow(clippy::too_many_arguments)]
pub fn run_sync_file_with_drift(
	target: &client_util::TargetSession,
	path: PathBuf,
	direction: &str,
	expected_hash: Option<String>,
	force: bool,
	fail_on_remote_drift: bool,
	force_overwrite: bool,
	validate: bool,
	timeout_ms: u64,
) -> Result<Value> {
	let client = client_util::shared_client();
	let resp = client_util::with_headers_timeout(
		client
			.post(format!("{}/sync-file", target.address))
			.json(&SyncFilePayload {
				path,
				direction: direction.to_owned(),
				expected_hash,
				force,
				fail_on_remote_drift,
				force_overwrite,
				validate,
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
