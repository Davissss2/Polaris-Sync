//! Zero-extra-dependency Self-Updater & Non-Blocking Background Auto-Update Engine for Polaris.
//!
//! - Resolves the latest GitHub Release tag via HTTP redirect (avoids the 60 req/hr API rate limit).
//! - Verifies downloaded `.zip` and `Polaris.rbxm` assets cryptographically via SHA-256 against
//!   `SHA256SUMS.txt` using `polaris::core::hash::sha256_hex`.
//! - Atomically self-replaces the running binary on Windows (`.old` rename-swap) and Unix (temp + rename),
//!   mirrors any separate installed binary (`~/.polaris/bin` / `%LOCALAPPDATA%\Polaris\bin`), and
//!   optionally refreshes an already-installed Roblox Studio `Polaris.rbxm` plugin to stay in protocol sync.
//! - Background mode spawns detached at most once per 12h for installed binaries (never in `target/` or CI),
//!   with zero startup latency and opt-out via `POLARIS_NO_AUTO_UPDATE=1` or `polaris update --auto off`.

use anyhow::{bail, Context, Result};
use clap::{Parser, ValueEnum};
use colored::Colorize;
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
	env, fs,
	path::{Path, PathBuf},
	process::{Command, Stdio},
	time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::{argon_info, argon_warn, cli::Cli, core::hash::sha256_hex, util};

const DEFAULT_REPO: &str = "Davissss2/Polaris-Sync";
const CHECK_INTERVAL_SECS: u64 = 12 * 3600; // 12 hours

/// Check for updates, apply verified GitHub releases, or configure background auto-update
#[derive(Parser)]
#[command(visible_aliases = ["self-update", "self_update"])]
pub struct Update {
	/// Only check whether a newer release exists without downloading or installing
	#[arg(short, long)]
	pub check: bool,

	/// Reinstall even when already running the latest version
	#[arg(short, long)]
	pub force: bool,

	/// Install a specific release tag (e.g. `v0.2.0`) instead of `latest`
	#[arg(long, value_name = "TAG")]
	pub version: Option<String>,

	/// Configure background auto-update policy (`on`, `notify`, `off`)
	#[arg(long, value_enum, value_name = "MODE")]
	pub auto: Option<AutoPolicy>,

	/// Skip updating an already-installed Roblox Studio `Polaris.rbxm` plugin
	#[arg(long)]
	pub no_plugin: bool,

	/// Allow manual installation of a legacy release that does not publish `SHA256SUMS.txt`
	#[arg(long)]
	pub allow_unsigned: bool,

	/// Internal detached background worker mode
	#[arg(long, hide = true)]
	pub background: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum AutoPolicy {
	#[value(alias = "auto")]
	On,
	Notify,
	Off,
}

impl AutoPolicy {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::On => "auto",
			Self::Notify => "notify",
			Self::Off => "off",
		}
	}
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateState {
	#[serde(default = "default_policy")]
	pub policy: String, // "auto" | "notify" | "off"
	#[serde(default)]
	pub last_check_epoch: u64,
	#[serde(default)]
	pub latest_version: Option<String>,
	#[serde(default)]
	pub last_updated_from: Option<String>,
	#[serde(default)]
	pub last_error: Option<String>,
}

fn default_policy() -> String {
	String::from("auto")
}

impl Default for UpdateState {
	fn default() -> Self {
		Self {
			policy: default_policy(),
			last_check_epoch: 0,
			latest_version: None,
			last_updated_from: None,
			last_error: None,
		}
	}
}

fn now_epoch() -> u64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map(|d| d.as_secs())
		.unwrap_or(0)
}

fn update_repo() -> String {
	env::var("POLARIS_UPDATE_REPO")
		.ok()
		.map(|s| s.trim().to_owned())
		.filter(|s| !s.is_empty())
		.unwrap_or_else(|| DEFAULT_REPO.to_owned())
}

fn state_file_path() -> Option<PathBuf> {
	util::get_data_dir().ok().map(|dir| dir.join("update-state.json"))
}

pub fn load_update_state() -> UpdateState {
	let Some(path) = state_file_path() else {
		return UpdateState::default();
	};
	fs::read_to_string(&path)
		.ok()
		.and_then(|raw| serde_json::from_str::<UpdateState>(&raw).ok())
		.unwrap_or_default()
}

fn save_update_state(state: &UpdateState) {
	let Some(path) = state_file_path() else {
		return;
	};
	if let Some(parent) = path.parent() {
		let _ = fs::create_dir_all(parent);
	}
	if let Ok(text) = serde_json::to_string_pretty(state) {
		let _ = fs::write(&path, text);
	}
}

/// Parse a semver string like `"v0.2.0"` or `"0.1.9-rc1"` into `(major, minor, patch, is_stable)`.
pub fn parse_semver(raw: &str) -> Option<(u32, u32, u32, bool)> {
	let trimmed = raw.trim().trim_start_matches(['v', 'V']);
	let (core, pre) = match trimmed.split_once(['-', '+']) {
		Some((c, rest)) => (c, !rest.is_empty()),
		None => (trimmed, false),
	};
	let mut parts = core.split('.');
	let major = parts.next()?.parse::<u32>().ok()?;
	let minor = parts.next()?.parse::<u32>().ok()?;
	let patch = parts.next().unwrap_or("0").parse::<u32>().ok()?;
	Some((major, minor, patch, !pre))
}

pub fn is_newer_version(candidate: &str, current: &str) -> bool {
	match (parse_semver(candidate), parse_semver(current)) {
		(Some(a), Some(b)) => a > b,
		_ => false,
	}
}

pub fn extract_tag_from_url(url: &str) -> Option<String> {
	let idx = url.find("/tag/")?;
	let rest = &url[idx + 5..];
	let tag = rest.split(['?', '#', '/']).next()?.trim();
	if tag.is_empty() {
		None
	} else {
		Some(tag.to_owned())
	}
}

pub fn parse_sha256sum_for_asset(sums_text: &str, asset_name: &str) -> Option<String> {
	for line in sums_text.lines() {
		let line = line.trim();
		if line.is_empty() || line.starts_with('#') {
			continue;
		}
		let mut parts = line.split_whitespace();
		let hash = parts.next()?;
		let name = parts.next()?.trim_start_matches('*');
		let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
		if (name == asset_name || base == asset_name) && hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit())
		{
			return Some(hash.to_ascii_lowercase());
		}
	}
	None
}

pub fn platform_label() -> Option<&'static str> {
	match (env::consts::OS, env::consts::ARCH) {
		("windows", "x86_64") => Some("windows-x86_64"),
		("windows", "aarch64") => Some("windows-aarch64"),
		("linux", "x86_64") => Some("linux-x86_64"),
		("linux", "aarch64") => Some("linux-aarch64"),
		("macos", "x86_64") => Some("macos-x86_64"),
		("macos", "aarch64") => Some("macos-aarch64"),
		_ => None,
	}
}

pub fn is_dev_or_ci_path(exe: &Path) -> bool {
	let lower = exe.to_string_lossy().to_ascii_lowercase().replace('\\', "/");
	lower.contains("/target/debug/")
		|| lower.contains("/target/release/")
		|| lower.contains("/target/dist/")
		|| lower.contains("/deps/")
}

fn is_dev_or_ci_binary(exe: &Path) -> bool {
	if env::var("POLARIS_NO_AUTO_UPDATE")
		.ok()
		.is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
	{
		return true;
	}
	if env::var_os("CI").is_some()
		|| env::var_os("GITHUB_ACTIONS").is_some()
		|| env::var_os("CARGO").is_some()
		|| env::var_os("CARGO_MANIFEST_DIR").is_some()
	{
		return true;
	}
	is_dev_or_ci_path(exe)
}

fn build_http_client(timeout_secs: u64) -> Result<Client> {
	Client::builder()
		.timeout(Duration::from_secs(timeout_secs))
		.user_agent(concat!("polaris-updater/", env!("CARGO_PKG_VERSION")))
		.build()
		.context("Failed to initialize HTTP client")
}

fn fetch_latest_tag(client: &Client, repo: &str) -> Result<String> {
	let url = format!("https://github.com/{repo}/releases/latest");
	let resp = client
		.get(&url)
		.send()
		.with_context(|| format!("Failed to reach {url}"))?;
	if !resp.status().is_success() {
		bail!("Failed to resolve latest release from {url} (HTTP {})", resp.status());
	}
	let final_url = resp.url().as_str();
	extract_tag_from_url(final_url)
		.with_context(|| format!("Could not resolve latest release tag from redirect URL: {final_url}"))
}

fn download_bytes(client: &Client, url: &str) -> Result<Option<Vec<u8>>> {
	let resp = client
		.get(url)
		.send()
		.with_context(|| format!("Failed downloading {url}"))?;
	if resp.status().as_u16() == 404 {
		return Ok(None);
	}
	if !resp.status().is_success() {
		bail!("Download failed ({url}): HTTP {}", resp.status());
	}
	let bytes = resp
		.bytes()
		.with_context(|| format!("Failed reading body from {url}"))?;
	if bytes.is_empty() {
		bail!("Downloaded asset is empty: {url}");
	}
	Ok(Some(bytes.to_vec()))
}

fn extract_binary_from_zip(zip_bytes: &[u8]) -> Result<Vec<u8>> {
	let bin_name = if cfg!(windows) { "polaris.exe" } else { "polaris" };
	let stamp = format!("polaris-update-{}-{}", std::process::id(), now_epoch());
	let temp_dir = env::temp_dir().join(stamp);
	fs::create_dir_all(&temp_dir).with_context(|| format!("Failed creating {}", temp_dir.display()))?;

	let zip_path = temp_dir.join("polaris.zip");
	let result = (|| -> Result<Vec<u8>> {
		fs::write(&zip_path, zip_bytes).with_context(|| format!("Failed writing {}", zip_path.display()))?;

		#[cfg(windows)]
		{
			use std::os::windows::process::CommandExt;
			const CREATE_NO_WINDOW: u32 = 0x0800_0000;
			let ps_cmd = format!(
				"Expand-Archive -LiteralPath '{}' -DestinationPath '{}' -Force",
				zip_path.display().to_string().replace('\'', "''"),
				temp_dir.display().to_string().replace('\'', "''"),
			);
			let status = Command::new("powershell.exe")
				.args(["-NoProfile", "-NonInteractive", "-Command", &ps_cmd])
				.stdin(Stdio::null())
				.stdout(Stdio::null())
				.stderr(Stdio::piped())
				.creation_flags(CREATE_NO_WINDOW)
				.output()
				.context("Failed invoking powershell.exe Expand-Archive")?;
			if !status.status.success() {
				let stderr = String::from_utf8_lossy(&status.stderr);
				bail!("Failed extracting release archive: {}", stderr.trim());
			}
		}

		#[cfg(not(windows))]
		{
			let unzip_ok = Command::new("unzip")
				.args(["-oq", &zip_path.to_string_lossy(), "-d", &temp_dir.to_string_lossy()])
				.stdin(Stdio::null())
				.stdout(Stdio::null())
				.stderr(Stdio::null())
				.status()
				.map(|s| s.success())
				.unwrap_or(false);

			if !unzip_ok {
				let py_out = Command::new("python3")
					.args([
						"-m",
						"zipfile",
						"-e",
						&zip_path.to_string_lossy(),
						&temp_dir.to_string_lossy(),
					])
					.stdin(Stdio::null())
					.stdout(Stdio::null())
					.stderr(Stdio::piped())
					.output()
					.context("Neither `unzip` nor `python3` is available to extract release archive")?;
				if !py_out.status.success() {
					let stderr = String::from_utf8_lossy(&py_out.stderr);
					bail!("Failed extracting release archive: {}", stderr.trim());
				}
			}
		}

		let extracted = find_file_recursive(&temp_dir, bin_name)
			.with_context(|| format!("Downloaded archive does not contain `{bin_name}`"))?;
		fs::read(&extracted).with_context(|| format!("Failed reading extracted binary {}", extracted.display()))
	})();

	let _ = fs::remove_dir_all(&temp_dir);
	result
}

fn find_file_recursive(dir: &Path, filename: &str) -> Option<PathBuf> {
	let entries = fs::read_dir(dir).ok()?;
	for entry in entries.flatten() {
		let path = entry.path();
		if path.is_file() && path.file_name().and_then(|s| s.to_str()) == Some(filename) {
			return Some(path);
		}
		if path.is_dir() {
			if let Some(found) = find_file_recursive(&path, filename) {
				return Some(found);
			}
		}
	}
	None
}

pub fn atomic_replace_binary(target: &Path, new_bytes: &[u8]) -> Result<()> {
	let parent = target.parent().context("Cannot determine executable directory")?;
	let fname = target.file_name().and_then(|s| s.to_str()).unwrap_or("polaris");
	let staged = parent.join(format!("{fname}.new"));
	fs::write(&staged, new_bytes).with_context(|| format!("Failed writing staged binary {}", staged.display()))?;

	#[cfg(unix)]
	{
		use std::os::unix::fs::PermissionsExt;
		let _ = fs::set_permissions(&staged, fs::Permissions::from_mode(0o755));
		if let Err(err) = fs::rename(&staged, target) {
			let _ = fs::remove_file(&staged);
			bail!("Failed installing {} -> {}: {err}", staged.display(), target.display());
		}
	}

	#[cfg(windows)]
	{
		let backup = parent.join(format!("{fname}.old"));
		let _ = fs::remove_file(&backup);
		if target.exists() {
			if let Err(err) = fs::rename(target, &backup) {
				let _ = fs::remove_file(&staged);
				bail!("Failed backing up {} -> {}: {err}", target.display(), backup.display());
			}
		}
		if let Err(err) = fs::rename(&staged, target) {
			let _ = fs::rename(&backup, target);
			let _ = fs::remove_file(&staged);
			bail!("Failed installing {} -> {}: {err}", staged.display(), target.display());
		}
	}

	Ok(())
}

/// Best-effort mirror sync to alternate standard Polaris install locations if present and distinct.
fn sync_installed_mirrors(current_exe: &Path, new_bytes: &[u8]) {
	let bin_name = if cfg!(windows) { "polaris.exe" } else { "polaris" };
	let mut candidates = Vec::new();

	if let Ok(data_dir) = util::get_data_dir() {
		candidates.push(data_dir.join("bin").join(bin_name));
	}
	#[cfg(windows)]
	if let Some(local_app_data) = env::var_os("LOCALAPPDATA") {
		candidates.push(PathBuf::from(local_app_data).join("Polaris").join("bin").join(bin_name));
	}

	let current_canon = fs::canonicalize(current_exe).ok();
	for mirror in candidates {
		if !mirror.exists() {
			continue;
		}
		if fs::canonicalize(&mirror).ok() == current_canon {
			continue;
		}
		let _ = atomic_replace_binary(&mirror, new_bytes);
	}
}

/// Best-effort refresh of an already-installed `Polaris.rbxm` Studio plugin from the same release.
fn maybe_update_installed_plugin(
	client: &Client,
	base_url: &str,
	sums_text: Option<&str>,
	no_plugin: bool,
) -> Option<String> {
	if no_plugin {
		return None;
	}
	let plugin_path = util::get_plugin_path().ok()?;
	if !plugin_path.exists() {
		return None;
	}

	let plugin_url = format!("{base_url}/Polaris.rbxm");
	let bytes = download_bytes(client, &plugin_url).ok()??;

	if let Some(sums) = sums_text {
		if let Some(expected) = parse_sha256sum_for_asset(sums, "Polaris.rbxm") {
			let actual = sha256_hex(&bytes);
			if actual != expected {
				return None;
			}
		}
	}

	let temp = plugin_path.with_extension("rbxm.new");
	if fs::write(&temp, &bytes).is_ok() {
		if fs::rename(&temp, &plugin_path).is_ok() {
			return Some(plugin_path.display().to_string());
		}
		let _ = fs::remove_file(&temp);
	}
	None
}

/// Clean up leftover `<exe>.old` created during a previous Windows self-update (<0.1ms).
pub fn cleanup_old_binary() {
	#[cfg(windows)]
	if let Ok(exe) = env::current_exe() {
		if let (Some(parent), Some(fname)) = (exe.parent(), exe.file_name().and_then(|s| s.to_str())) {
			let old = parent.join(format!("{fname}.old"));
			if old.exists() {
				let _ = fs::remove_file(&old);
			}
		}
	}
}

/// Called once after CLI parsing: cleans `.old`, optionally prints cached `notify` reminder,
/// and spawns a detached background updater at most once per 12h (zero startup latency).
pub fn maybe_trigger_auto_update(is_update_cmd: bool, is_mcp_cmd: bool, is_json: bool) {
	cleanup_old_binary();
	if is_update_cmd {
		return;
	}
	let Ok(exe) = env::current_exe() else {
		return;
	};
	if is_dev_or_ci_binary(&exe) {
		return;
	}

	let state = load_update_state();
	let policy = state.policy.to_ascii_lowercase();
	if policy == "off" {
		return;
	}

	let cur = env!("CARGO_PKG_VERSION");
	if !is_mcp_cmd && !is_json && policy == "notify" {
		if let Some(ref latest) = state.latest_version {
			if is_newer_version(latest, cur) {
				eprintln!("[Polaris] Update available: v{cur} -> {latest} (run `polaris update`)");
			}
		}
	}

	let now = now_epoch();
	if now.saturating_sub(state.last_check_epoch) < CHECK_INTERVAL_SECS {
		return;
	}

	// Stamp immediately so parallel CLI/MCP bursts only spawn a single background worker.
	let mut stamped = state;
	stamped.last_check_epoch = now;
	save_update_state(&stamped);

	#[cfg(windows)]
	{
		let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
		let args = vec![String::from("update"), String::from("--background")];
		let _ = crate::program::spawn_windows_detached_raw(&exe, &args, &cwd);
	}
	#[cfg(not(windows))]
	{
		let mut child = Command::new(&exe);
		child
			.args(["update", "--background"])
			.stdin(Stdio::null())
			.stdout(Stdio::null())
			.stderr(Stdio::null());
		let _ = child.spawn();
	}
}

impl Update {
	pub fn main(self) -> Result<()> {
		if let Some(policy) = self.auto {
			let mut state = load_update_state();
			state.policy = policy.as_str().to_owned();
			save_update_state(&state);

			if !self.check && !self.force && self.version.is_none() && !self.background {
				if Cli::json() {
					println!(
						"{}",
						serde_json::to_string_pretty(&json!({
							"ok": true,
							"policy": state.policy,
							"currentVersion": env!("CARGO_PKG_VERSION"),
							"stateFile": state_file_path().map(|p| p.display().to_string()),
						}))?
					);
				} else {
					argon_info!("Polaris auto-update policy set to {}", state.policy.bold());
				}
				return Ok(());
			}
		}

		match self.perform_update() {
			Ok(report) => {
				if self.background {
					return Ok(());
				}
				if Cli::json() {
					println!("{}", serde_json::to_string_pretty(&report)?);
				} else if report["updated"].as_bool().unwrap_or(false) {
					argon_info!(
						"Updated Polaris v{} -> {} (SHA-256: {})",
						report["previousVersion"].as_str().unwrap_or("?"),
						report["installedVersion"].as_str().unwrap_or("?").bold(),
						report["sha256"].as_str().unwrap_or("?")
					);
					if let Some(plugin) = report["pluginUpdated"].as_str() {
						argon_info!(
							"Updated Roblox Studio plugin at {}. Reload plugins in Studio to apply.",
							plugin.bold()
						);
					}
				} else if report["updateAvailable"].as_bool().unwrap_or(false) {
					argon_info!(
						"Update available: v{} -> {} (run {} to install)",
						report["currentVersion"].as_str().unwrap_or("?"),
						report["latestVersion"].as_str().unwrap_or("?").bold(),
						"polaris update".bold()
					);
				} else {
					argon_info!(
						"Polaris v{} is up to date (latest: {}, auto-update: {})",
						report["currentVersion"].as_str().unwrap_or("?"),
						report["latestVersion"].as_str().unwrap_or("?"),
						report["policy"].as_str().unwrap_or("auto")
					);
				}
				Ok(())
			}
			Err(err) => {
				let mut state = load_update_state();
				state.last_error = Some(err.to_string());
				save_update_state(&state);
				if self.background {
					return Ok(());
				}
				Err(err)
			}
		}
	}

	fn perform_update(&self) -> Result<Value> {
		let repo = update_repo();
		let cur_ver = env!("CARGO_PKG_VERSION");
		let mut state = load_update_state();
		let client = build_http_client(120)?;

		let latest_tag = match &self.version {
			Some(tag) => tag.trim().to_owned(),
			None => fetch_latest_tag(&client, &repo)?,
		};

		state.last_check_epoch = now_epoch();
		state.latest_version = Some(latest_tag.clone());
		state.last_error = None;

		let newer = is_newer_version(&latest_tag, cur_ver);
		if self.check || (!newer && !self.force && self.version.is_none()) {
			save_update_state(&state);
			return Ok(json!({
				"ok": true,
				"updated": false,
				"currentVersion": cur_ver,
				"latestVersion": latest_tag,
				"updateAvailable": newer,
				"policy": state.policy,
			}));
		}

		if self.background && state.policy.eq_ignore_ascii_case("notify") {
			save_update_state(&state);
			return Ok(json!({
				"ok": true,
				"updated": false,
				"notified": true,
				"currentVersion": cur_ver,
				"latestVersion": latest_tag,
				"updateAvailable": newer,
				"policy": state.policy,
			}));
		}

		let label = platform_label().with_context(|| {
			format!(
				"No prebuilt binary for {}-{}. Update from source via: cargo install --git https://github.com/{repo}",
				env::consts::OS,
				env::consts::ARCH,
			)
		})?;

		let asset_name = format!("polaris-{latest_tag}-{label}.zip");
		let base_url = format!("https://github.com/{repo}/releases/download/{latest_tag}");

		let sums_opt = download_bytes(&client, &format!("{base_url}/SHA256SUMS.txt"))?;
		let sums_text = sums_opt.as_deref().map(|b| String::from_utf8_lossy(b).into_owned());

		let expected_hash = match &sums_text {
			Some(text) => Some(
				parse_sha256sum_for_asset(text, &asset_name)
					.with_context(|| format!("SHA256SUMS.txt does not list checksum for {asset_name}"))?,
			),
			None if self.background => {
				bail!("Release {latest_tag} does not publish SHA256SUMS.txt; skipping background auto-update");
			}
			None if !self.allow_unsigned => {
				bail!(
					"Release {latest_tag} does not publish SHA256SUMS.txt. Re-run with --allow-unsigned to install anyway."
				);
			}
			None => {
				if !Cli::json() {
					argon_warn!("Installing {latest_tag} without SHA256SUMS.txt verification (--allow-unsigned)");
				}
				None
			}
		};

		let zip_url = format!("{base_url}/{asset_name}");
		let zip_bytes =
			download_bytes(&client, &zip_url)?.with_context(|| format!("Release asset not found: {zip_url}"))?;

		let actual_hash = sha256_hex(&zip_bytes);
		if let Some(expected) = expected_hash {
			if actual_hash != expected {
				bail!("SHA-256 verification failed for {asset_name}! expected {expected}, got {actual_hash}");
			}
		}

		let bin_bytes = extract_binary_from_zip(&zip_bytes)?;
		let exe = env::current_exe().context("Failed resolving current executable path")?;
		atomic_replace_binary(&exe, &bin_bytes)?;
		sync_installed_mirrors(&exe, &bin_bytes);

		let plugin_updated = maybe_update_installed_plugin(&client, &base_url, sums_text.as_deref(), self.no_plugin);

		state.last_updated_from = Some(cur_ver.to_owned());
		save_update_state(&state);

		Ok(json!({
			"ok": true,
			"updated": true,
			"previousVersion": cur_ver,
			"installedVersion": latest_tag,
			"asset": asset_name,
			"sha256": actual_hash,
			"binary": exe.display().to_string(),
			"pluginUpdated": plugin_updated,
			"policy": state.policy,
		}))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn semver_comparison_works() {
		assert!(is_newer_version("v0.2.0", "0.1.9"));
		assert!(is_newer_version("v1.0.0", "0.9.9"));
		assert!(!is_newer_version("v0.1.9", "0.1.9"));
		assert!(!is_newer_version("v0.1.8", "0.1.9"));
		assert!(is_newer_version("v0.2.0", "0.2.0-rc1"));
		assert!(!is_newer_version("v0.2.0-rc1", "0.2.0"));
	}

	#[test]
	fn tag_and_checksum_parsing() {
		assert_eq!(
			extract_tag_from_url("https://github.com/Davissss2/Polaris-Sync/releases/tag/v0.2.0").as_deref(),
			Some("v0.2.0")
		);
		assert_eq!(
			extract_tag_from_url("https://github.com/Davissss2/Polaris-Sync/releases/latest"),
			None
		);

		let sums =
			"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  polaris-v0.2.0-windows-x86_64.zip\n\
					e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855 *dist/Polaris.rbxm\n";
		assert_eq!(
			parse_sha256sum_for_asset(sums, "polaris-v0.2.0-windows-x86_64.zip").as_deref(),
			Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
		);
		assert_eq!(
			parse_sha256sum_for_asset(sums, "Polaris.rbxm").as_deref(),
			Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
		);
		assert_eq!(parse_sha256sum_for_asset(sums, "missing.zip"), None);
	}

	#[test]
	fn dev_path_detection() {
		assert!(is_dev_or_ci_path(Path::new(
			r"C:\Users\dev\Polaris\target\debug\polaris.exe"
		)));
		assert!(is_dev_or_ci_path(Path::new("/repo/target/release/polaris")));
		assert!(is_dev_or_ci_path(Path::new("/repo/target/dist/polaris")));
		assert!(!is_dev_or_ci_path(Path::new(
			r"C:\Users\dev\AppData\Local\Polaris\bin\polaris.exe"
		)));
		assert!(!is_dev_or_ci_path(Path::new("/home/user/.local/bin/polaris")));
	}

	#[test]
	fn atomic_replace_binary_swaps_contents() {
		let dir = env::temp_dir().join(format!("polaris-swap-test-{}", std::process::id()));
		let _ = fs::create_dir_all(&dir);
		let target = dir.join("fake-polaris.bin");
		fs::write(&target, b"old-binary").unwrap();

		atomic_replace_binary(&target, b"new-binary").unwrap();
		assert_eq!(fs::read(&target).unwrap(), b"new-binary");

		let _ = fs::remove_dir_all(&dir);
	}
}
