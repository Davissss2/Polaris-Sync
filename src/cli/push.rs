use anyhow::Result;
use clap::Parser;
use serde::Serialize;
use serde_json::Value;
use std::path::PathBuf;

use crate::{
	argon_error, argon_info,
	cli::{client_util, exec::ExecMode, Cli},
};

/// One-shot push of local disk changes to the connected Roblox Studio session
#[derive(Parser)]
pub struct Push {
	/// Project path
	#[arg()]
	project: Option<PathBuf>,

	/// Project path (alias for positional `<PROJECT>`)
	#[arg(long = "project", value_name = "PATH", conflicts_with = "project")]
	project_flag: Option<PathBuf>,

	/// Push directly to the live Roblox Studio session (default)
	#[arg(long)]
	studio: bool,

	/// Target Studio mode (`edit` required for mutations; `server`/`client` blocked with IN_PLAY_MODE)
	#[arg(short = 'm', long, value_enum, default_value_t = ExecMode::Edit)]
	mode: ExecMode,

	/// Only push Luau scripts (never touch Studio UI, PBR models, or Audio)
	#[arg(long)]
	scripts_only: bool,

	/// Preview changes without applying them to Studio
	#[arg(long)]
	dry_run: bool,

	/// Skip Luau syntax & Studio loadstring compile validation before pushing
	#[arg(long, alias = "no-check")]
	no_validate: bool,

	/// Force waiting for Studio ACK even when no disk delta was detected
	#[arg(long)]
	force: bool,

	/// Abort push if any script changed in Studio since the last baseline (default: on)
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

	/// SHA-256 verification scope in Studio: auto, changed, all, or none
	#[arg(long, default_value = "auto")]
	verify_scope: String,

	/// Timeout in seconds waiting for Studio acknowledgement
	#[arg(short = 't', long, default_value_t = 15)]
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
struct PushPayload {
	#[serde(skip_serializing_if = "Option::is_none")]
	scripts_only: Option<bool>,
	validate: bool,
	dry_run: bool,
	force_full: bool,
	fail_on_remote_drift: bool,
	force_overwrite: bool,
	mode: String,
	verify_scope: String,
	timeout_ms: u64,
}

impl Push {
	pub fn main(self) -> Result<()> {
		let _ = self.studio;
		let project_path = client_util::resolve_optional_project(self.project.or(self.project_flag));
		let target = client_util::resolve_target(project_path.as_deref(), self.session, self.host, self.port)?;
		let timeout_ms = self.timeout.saturating_mul(1000).clamp(1000, 120_000);

		let value = run_push_with_drift(
			&target,
			self.scripts_only.then_some(true),
			!self.no_validate,
			self.dry_run,
			self.force,
			self.fail_on_remote_drift,
			self.force_overwrite,
			self.mode.as_str(),
			&self.verify_scope,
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
			let additions = value["additions"].as_u64().unwrap_or(0);
			let updates = value["updates"].as_u64().unwrap_or(0);
			let removals = value["removals"].as_u64().unwrap_or(0);
			let ack = value["acknowledged"].as_bool().unwrap_or(false);
			let in_sync = value["inSync"].as_bool().unwrap_or(false);
			let checked = value["checkedScripts"].as_u64().unwrap_or(0);

			if self.dry_run {
				argon_info!(
					"Dry-run push: +{additions} ~{updates} -{removals} (inSync: {in_sync}, checked: {checked})"
				);
			} else {
				argon_info!(
					"Pushed changes to Studio: +{additions} ~{updates} -{removals} (acknowledged: {ack}, inSync: {in_sync}, checked: {checked})"
				);
			}
		} else {
			let err = value["error"].as_str().unwrap_or("Push failed");
			argon_error!("Push failed: {err}");
			if let Some(errors) = value["compileErrors"].as_array() {
				for issue in errors {
					eprintln!(
						"  {}:{}: {}",
						issue["file"].as_str().unwrap_or("<script>"),
						issue["line"].as_u64().unwrap_or(0),
						issue["msg"].as_str().unwrap_or(""),
					);
				}
			} else if let Some(drifted) = value["driftedScripts"].as_array() {
				for item in drifted {
					eprintln!(
						"  [DRIFT] {} ({}): studio={} baseline={} disk={} ({})",
						item["file"].as_str().unwrap_or("<script>"),
						item["instancePath"].as_str().unwrap_or("?"),
						item["studioSha"].as_str().unwrap_or("none"),
						item["baselineSha"].as_str().unwrap_or("none"),
						item["diskSha"].as_str().unwrap_or("none"),
						item["reason"].as_str().unwrap_or("drift"),
					);
				}
			} else if let Some(errors) = value["validationErrors"].as_array() {
				for issue in errors {
					eprintln!(
						"  {}:{}:{}: {}",
						issue["file"].as_str().unwrap_or("<script>"),
						issue["line"].as_u64().unwrap_or(0),
						issue["column"].as_u64().unwrap_or(0),
						issue["message"].as_str().unwrap_or(""),
					);
				}
			}
			std::process::exit(1);
		}

		Ok(())
	}
}

#[allow(dead_code)]
pub fn run_push(
	target: &client_util::TargetSession,
	scripts_only: Option<bool>,
	validate: bool,
	dry_run: bool,
	force_full: bool,
	mode: &str,
	timeout_ms: u64,
) -> Result<Value> {
	run_push_with_scope(
		target,
		scripts_only,
		validate,
		dry_run,
		force_full,
		mode,
		"auto",
		timeout_ms,
	)
}

#[allow(clippy::too_many_arguments)]
pub fn run_push_with_scope(
	target: &client_util::TargetSession,
	scripts_only: Option<bool>,
	validate: bool,
	dry_run: bool,
	force_full: bool,
	mode: &str,
	verify_scope: &str,
	timeout_ms: u64,
) -> Result<Value> {
	run_push_with_drift(
		target,
		scripts_only,
		validate,
		dry_run,
		force_full,
		true,
		false,
		mode,
		verify_scope,
		timeout_ms,
	)
}

#[allow(clippy::too_many_arguments)]
pub fn run_push_with_drift(
	target: &client_util::TargetSession,
	scripts_only: Option<bool>,
	validate: bool,
	dry_run: bool,
	force_full: bool,
	fail_on_remote_drift: bool,
	force_overwrite: bool,
	mode: &str,
	verify_scope: &str,
	timeout_ms: u64,
) -> Result<Value> {
	let client = client_util::shared_client();
	let resp = client_util::with_headers_timeout(
		client.post(format!("{}/push", target.address)).json(&PushPayload {
			scripts_only,
			validate,
			dry_run,
			force_full,
			fail_on_remote_drift,
			force_overwrite,
			mode: mode.to_owned(),
			verify_scope: verify_scope.to_owned(),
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

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn push_cli_drift_flags_default_on_and_opt_out() {
		let p = Push::try_parse_from(["push"]).unwrap();
		assert!(p.fail_on_remote_drift);
		assert!(!p.force_overwrite);

		let p2 = Push::try_parse_from(["push", "--fail-on-remote-drift", "games/Test"]).unwrap();
		assert!(p2.fail_on_remote_drift);
		assert_eq!(p2.project.as_deref(), Some(std::path::Path::new("games/Test")));

		let p3 = Push::try_parse_from(["push", "--fail-on-remote-drift=false", "games/Test"]).unwrap();
		assert!(!p3.fail_on_remote_drift);
		assert_eq!(p3.project.as_deref(), Some(std::path::Path::new("games/Test")));

		let p4 = Push::try_parse_from(["push", "--force-overwrite"]).unwrap();
		assert!(p4.force_overwrite);
	}
}
