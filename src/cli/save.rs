use anyhow::Result;
use clap::Parser;
use serde::Serialize;
use serde_json::Value;
use std::path::PathBuf;

#[cfg(target_os = "windows")]
use keybd_event::{KeyBondingInstance, KeyboardKey};
#[cfg(target_os = "macos")]
use std::process::Command;

use crate::{
	argon_error, argon_info,
	cli::{client_util, Cli},
	studio,
};

/// Commit Team Create script drafts and trigger native Roblox Studio save
#[derive(Parser)]
pub struct Save {
	/// Notes or description recorded in the save waypoint / Team Create log
	#[arg(short = 'n', long)]
	notes: Option<String>,

	/// Do not fall back to focusing Studio and sending Ctrl+S / Cmd+S
	#[arg(long)]
	no_shortcut: bool,

	/// Project path (for multi-project routing)
	#[arg(long)]
	project: Option<PathBuf>,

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
struct SavePayload {
	#[serde(skip_serializing_if = "Option::is_none")]
	notes: Option<String>,
	timeout_ms: u64,
}

impl Save {
	pub fn main(self) -> Result<()> {
		let project_path = client_util::resolve_optional_project(self.project);
		let target = client_util::resolve_target(project_path.as_deref(), self.session, self.host, self.port)?;
		let timeout_ms = self.timeout.saturating_mul(1000).clamp(1000, 120_000);

		let value = run_save(&target, self.notes.as_deref(), !self.no_shortcut, timeout_ms)?;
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
				"Studio save status: {} (drafts committed: {}, version: {})",
				value["status"].as_str().unwrap_or("Saved"),
				value["draftsCommitted"].as_u64().unwrap_or(0),
				value["version"].as_u64().unwrap_or(0)
			);
		} else {
			argon_error!("Save failed: {}", value["error"].as_str().unwrap_or("unknown error"));
			std::process::exit(1);
		}

		Ok(())
	}
}

pub fn run_save(
	target: &client_util::TargetSession,
	notes: Option<&str>,
	allow_shortcut: bool,
	timeout_ms: u64,
) -> Result<Value> {
	let client = client_util::shared_client();
	let resp = client_util::with_headers_timeout(
		client.post(format!("{}/save", target.address)).json(&SavePayload {
			notes: notes.map(str::to_owned),
			timeout_ms,
		}),
		target,
		timeout_ms + 5000,
	)
	.send()?;

	let text = resp.text()?;
	let mut value: Value = serde_json::from_str(&text).unwrap_or_else(|_| {
		serde_json::json!({
			"ok": false,
			"error": text,
		})
	});

	let needs_shortcut = value["needsShortcut"].as_bool().unwrap_or(false);
	let ok = value["ok"].as_bool().unwrap_or(false);

	if ok && needs_shortcut && allow_shortcut {
		let target_title = client_util::fetch_daemon_status(target)
			.and_then(|s| s.clients.into_iter().next())
			.filter(|name| !name.trim().is_empty());

		match send_save_shortcut(target_title) {
			Ok(()) => {
				if let Some(obj) = value.as_object_mut() {
					obj.insert(String::from("status"), Value::String(String::from("Saved")));
					obj.insert(String::from("method"), Value::String(String::from("shortcut")));
				}
			}
			Err(err) => {
				if let Some(obj) = value.as_object_mut() {
					obj.insert(String::from("shortcutError"), Value::String(err.to_string()));
				}
			}
		}
	}

	Ok(value)
}

fn send_save_shortcut(target_title: Option<String>) -> Result<()> {
	let studio_count = studio::count_windows().unwrap_or(1);

	#[cfg(target_os = "windows")]
	{
		if !studio::is_running(None)? {
			anyhow::bail!("Roblox Studio window not found");
		}
		if let Some(title) = target_title {
			if let Err(err) = studio::focus(Some(title)) {
				if studio_count > 1 {
					anyhow::bail!(
						"Refused to send Ctrl+S with {studio_count} Studio windows open because target window could not be matched uniquely ({err})"
					);
				}
				studio::focus(None)?;
			}
		} else if studio_count > 1 {
			anyhow::bail!(
				"Refused to send blind Ctrl+S while {studio_count} Roblox Studio windows are open"
			);
		} else {
			studio::focus(None)?;
		}
		let mut kb = KeyBondingInstance::new().map_err(|e| anyhow::anyhow!("{e:?}"))?;
		kb.has_ctrl(true);
		kb.add_key(KeyboardKey::KeyS);
		kb.launching();
		Ok(())
	}

	#[cfg(target_os = "macos")]
	{
		if !studio::is_running(None)? {
			anyhow::bail!("Roblox Studio window not found");
		}
		if let Some(title) = target_title {
			if let Err(err) = studio::focus(Some(title)) {
				if studio_count > 1 {
					anyhow::bail!(
						"Refused to send Cmd+S with {studio_count} Studio windows open because target window could not be matched uniquely ({err})"
					);
				}
				studio::focus(None)?;
			}
		} else if studio_count > 1 {
			anyhow::bail!(
				"Refused to send blind Cmd+S while {studio_count} Roblox Studio windows are open"
			);
		} else {
			studio::focus(None)?;
		}
		Command::new("osascript")
			.args([
				"-e",
				r#"tell application "System Events" to keystroke "s" using command down"#,
			])
			.output()?;
		Ok(())
	}

	#[cfg(target_os = "linux")]
	{
		let _ = (studio::is_running(None), target_title, studio_count);
		anyhow::bail!("Save shortcut fallback is not supported on Linux")
	}
}
