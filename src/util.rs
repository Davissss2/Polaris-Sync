use anyhow::{Context, Result};
use colored::Colorize;
use directories::UserDirs;
use env_logger::WriteStyle;
use json_formatter::JsonFormatter;
use log::{warn, LevelFilter};
use rbx_dom_weak::types::Variant;
use rbx_reflection::{ClassTag, ReflectionDatabase};
use roblox_install::RobloxStudio;
use serde::Serialize;
use std::{
	env, fs,
	path::{Path, PathBuf},
	process::Command,
};
use uuid::Uuid;

use crate::{ext::ResultExt, Properties};

/// Returns the `.polaris` data directory, migrating the legacy
/// `.argon` directory from previous versions when possible
pub fn get_data_dir() -> Result<PathBuf> {
	let user_dirs = UserDirs::new().context("Failed to get user directory")?;
	let home_dir = user_dirs.home_dir();

	let data_dir = home_dir.join(".polaris");
	let legacy_dir = home_dir.join(".argon");

	if !data_dir.exists() && legacy_dir.exists() {
		if let Err(err) = fs::rename(&legacy_dir, &data_dir) {
			warn!("Failed to migrate legacy data directory: {err}");

			return Ok(legacy_dir);
		}
	}

	Ok(data_dir)
}

/// Returns the session token, creating one on first use
pub fn get_or_create_token() -> Result<String> {
	if let Some(token) = read_token() {
		return Ok(token);
	}

	let path = get_data_dir()?.join("token");
	let token = Uuid::new_v4().simple().to_string();
	let token = token[..16].to_owned();

	fs::write(&path, &token)?;

	Ok(token)
}

/// Reads the session token if one has been created already
pub fn read_token() -> Option<String> {
	let path = get_data_dir().ok()?.join("token");

	if !path.exists() {
		return None;
	}

	let token = fs::read_to_string(path).ok()?.trim().to_owned();

	if token.is_empty() {
		None
	} else {
		Some(token)
	}
}

/// Returns the Git or local username of the current user
pub fn get_username() -> String {
	if let Ok(output) = Command::new("git").arg("config").arg("user.name").output() {
		let username = String::from_utf8_lossy(&output.stdout).trim().to_owned();

		if !username.is_empty() {
			return username;
		}
	}

	whoami::username()
}

pub fn get_plugin_path() -> Result<PathBuf> {
	Ok(RobloxStudio::locate()?.plugins_path().join("Polaris.rbxm"))
}

/// Checks if the given `class` is a service
pub fn is_service(class: &str) -> bool {
	let descriptor = get_reflection_database().classes.get(class);

	let has_tag = if let Some(descriptor) = descriptor {
		descriptor.tags.contains(&ClassTag::Service)
	} else {
		false
	};

	has_tag || class == "StarterPlayerScripts" || class == "StarterCharacterScripts"
}

/// Checks if the given `class` is a script
pub fn is_script(class: &str) -> bool {
	class == "Script" || class == "LocalScript" || class == "ModuleScript"
}

/// Kills the process with the given `pid`
pub fn kill_process(pid: u32) {
	#[cfg(not(target_os = "windows"))]
	{
		// Kill main process
		Command::new("kill").arg(pid.to_string()).output().ok();

		// Kill child processes
		Command::new("pkill").arg("-P").arg(pid.to_string()).output().ok();
	}

	// Kill both main and child processes
	#[cfg(target_os = "windows")]
	Command::new("TASKKILL")
		.arg("/F")
		.arg("/T")
		.args(["/PID", &pid.to_string()])
		.output()
		.ok();
}

/// Best-effort check to detect whether `pid` is a `polaris mcp` server process.
/// Used to guarantee `polaris serve stop`, `polaris stop`, and MCP project switching
/// never accidentally terminate an active MCP server sharing the `polaris` binary.
pub fn is_mcp_process(pid: u32) -> bool {
	if pid == std::process::id() {
		return true;
	}

	#[cfg(target_os = "windows")]
	{
		use std::os::windows::process::CommandExt;
		let script = format!(
			"$p = Get-CimInstance Win32_Process -Filter \"ProcessId = {pid}\" -ErrorAction SilentlyContinue; \
			 if ($p -and $p.CommandLine) {{ Write-Output $p.CommandLine }}"
		);
		let output = Command::new("powershell.exe")
			.args([
				"-NoProfile",
				"-NonInteractive",
				"-WindowStyle",
				"Hidden",
				"-Command",
				&script,
			])
			.creation_flags(0x0800_0000)
			.output();
		if let Ok(output) = output {
			let cmd = String::from_utf8_lossy(&output.stdout).to_lowercase();
			return cmd.split_whitespace().any(|tok| tok == "mcp");
		}
		false
	}

	#[cfg(not(target_os = "windows"))]
	{
		if let Ok(raw) = fs::read(format!("/proc/{pid}/cmdline")) {
			let cmd = String::from_utf8_lossy(&raw).to_lowercase();
			return cmd.split('\0').any(|tok| tok == "mcp");
		}
		if let Ok(output) = Command::new("ps")
			.args(["-p", &pid.to_string(), "-o", "args="])
			.output()
		{
			let cmd = String::from_utf8_lossy(&output.stdout).to_lowercase();
			return cmd.split_whitespace().any(|tok| tok == "mcp");
		}
		false
	}
}

/// Kills a `polaris serve` process while refusing to touch the current process
/// or any `polaris mcp` server process.
pub fn kill_serve_process(pid: u32) -> bool {
	if pid == std::process::id() || is_mcp_process(pid) {
		return false;
	}
	kill_process(pid);
	true
}

pub fn process_exists(pid: u32) -> bool {
	#[cfg(not(target_os = "windows"))]
	{
		if let Ok(output) = Command::new("kill").arg("-0").arg(pid.to_string()).output() {
			output.status.success()
		} else {
			false
		}
	}

	#[cfg(target_os = "windows")]
	{
		let output = Command::new("TASKLIST")
			.arg("/NH")
			.args(["/FI", &format!("PID eq {}", pid)])
			.output();

		if let Ok(output) = output {
			String::from_utf8_lossy(&output.stdout).contains("polaris.exe")
		} else {
			false
		}
	}
}

/// Returns progress bar styling
pub fn get_progress_style() -> (String, String) {
	let mut template = match env_log_style() {
		WriteStyle::Always => "PROGRESS: ".magenta().bold().to_string(),
		_ => "PROGRESS: ".into(),
	};
	template.push_str("[{bar:40}] ({bytes}/{total_bytes})");

	(template, String::from("=>-"))
}

/// Returns the `RUST_VERBOSE` environment variable
pub fn env_verbosity() -> LevelFilter {
	let verbosity = env::var("RUST_VERBOSE").unwrap_or("ERROR".into());

	match verbosity.as_str() {
		"OFF" => LevelFilter::Off,
		"ERROR" => LevelFilter::Error,
		"WARN" => LevelFilter::Warn,
		"INFO" => LevelFilter::Info,
		"DEBUG" => LevelFilter::Debug,
		"TRACE" => LevelFilter::Trace,
		_ => LevelFilter::Error,
	}
}

/// Returns the `RUST_LOG_STYLE` environment variable
pub fn env_log_style() -> WriteStyle {
	let log_style = env::var("RUST_LOG_STYLE").unwrap_or("auto".into());

	match log_style.as_str() {
		"always" => WriteStyle::Always,
		"never" => WriteStyle::Never,
		_ => WriteStyle::Auto,
	}
}

/// Returns the `RUST_BACKTRACE` environment variable
pub fn env_backtrace() -> bool {
	let backtrace = env::var("RUST_BACKTRACE").unwrap_or("0".into());
	backtrace == "1"
}

/// Returns the `RUST_YES` environment variable
pub fn env_yes() -> bool {
	let yes = env::var("RUST_YES").unwrap_or("0".into());
	yes == "1"
}

/// Removes Windows verbatim path prefixes (`\\?\` and `\\?\UNC\`) so paths stay
/// clean in JSON responses, VFS matching, and relative `$path` joins.
pub fn strip_verbatim_prefix(path: &Path) -> PathBuf {
	#[cfg(target_os = "windows")]
	{
		let raw = path.to_string_lossy();
		if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
			return PathBuf::from(format!(r"\\{unc}"));
		}
		if let Some(stripped) = raw.strip_prefix(r"\\?\") {
			return PathBuf::from(stripped);
		}
	}
	path.to_path_buf()
}

/// Returns line of code count from snapshot's properties
pub fn count_loc_from_properties(properties: &Properties) -> usize {
	let mut loc = 0;

	for value in properties.values() {
		if let Variant::String(value) = value {
			loc += value.lines().count();
		}
	}

	loc
}

/// Serializes value to a pretty-printed and sorted JSON
pub fn serialize_json<T: Serialize>(value: &T) -> Result<Vec<u8>> {
	let formatter = JsonFormatter::new()
		.with_array_breaks(false)
		.with_extra_newline(true)
		.with_sorted_keys(true)
		.with_max_decimals(4);

	formatter.to_vec(value).desc("Failed to serialize JSON")
}

/// Returns local or bundled reflection database
pub fn get_reflection_database() -> &'static ReflectionDatabase<'static> {
	rbx_reflection_database::get_local()
		.ok()
		.flatten()
		.unwrap_or_else(rbx_reflection_database::get_bundled)
}
