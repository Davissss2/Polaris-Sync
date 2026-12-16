use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use colored::Colorize;
use serde_json::{json, Value};
use std::{
	fs,
	path::{Path, PathBuf},
	process::Command,
	time::Duration,
};

use crate::{argon_info, argon_warn, cli::Cli};

const LUAU_LSP_API_LATEST: &str = "https://api.github.com/repos/JohnnyMorganz/luau-lsp/releases/latest";
const GLOBAL_TYPES_URLS: &[&str] = &[
	"https://raw.githubusercontent.com/JohnnyMorganz/luau-lsp/main/scripts/globalTypes.d.luau",
	"https://raw.githubusercontent.com/JohnnyMorganz/luau-lsp/main/scripts/globalTypes.d.lua",
];

/// Manage Polaris Luau typechecking toolchain (`luau-lsp` + Roblox `globalTypes.d.luau`)
#[derive(Parser)]
pub struct Toolchain {
	#[command(subcommand)]
	command: ToolchainCommand,
}

#[derive(Subcommand)]
enum ToolchainCommand {
	/// Download and install `luau-lsp` and Roblox `globalTypes.d.luau` into %LOCALAPPDATA%/Polaris/bin
	Install {
		/// Re-download even if already installed
		#[arg(long)]
		force: bool,

		/// Override installation directory
		#[arg(long)]
		dir: Option<PathBuf>,
	},
	/// Show status of installed Luau typecheckers and Roblox type definitions
	Status {
		/// Override installation directory to inspect
		#[arg(long)]
		dir: Option<PathBuf>,
	},
}

pub fn default_bin_dir() -> Result<PathBuf> {
	let base =
		directories::BaseDirs::new().ok_or_else(|| anyhow::anyhow!("Could not resolve user local data directory"))?;
	Ok(base.data_local_dir().join("Polaris").join("bin"))
}

fn platform_asset_name() -> Result<&'static str> {
	#[cfg(target_os = "windows")]
	{
		Ok("luau-lsp-win64.zip")
	}
	#[cfg(target_os = "macos")]
	{
		Ok("luau-lsp-macos.zip")
	}
	#[cfg(target_os = "linux")]
	{
		Ok("luau-lsp-linux.zip")
	}
	#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
	{
		bail!("Unsupported OS for automatic luau-lsp download")
	}
}

fn binary_filename() -> &'static str {
	#[cfg(target_os = "windows")]
	{
		"luau-lsp.exe"
	}
	#[cfg(not(target_os = "windows"))]
	{
		"luau-lsp"
	}
}

impl Toolchain {
	pub fn main(self) -> Result<()> {
		match self.command {
			ToolchainCommand::Install { force, dir } => {
				let res = install_toolchain(dir, force)?;
				if Cli::json() {
					println!("{}", serde_json::to_string_pretty(&res)?);
				} else {
					argon_info!(
						"Polaris toolchain ready in {} (luau-lsp: {}, globalTypes: {})",
						res["binDir"].as_str().unwrap_or("?").bold(),
						res["luauLsp"].as_str().unwrap_or("missing"),
						res["globalTypes"].as_str().unwrap_or("missing"),
					);
				}
				Ok(())
			}
			ToolchainCommand::Status { dir } => {
				let bin_dir = match dir {
					Some(d) => d,
					None => default_bin_dir()?,
				};
				let lsp_path = bin_dir.join(binary_filename());
				let types_path = bin_dir.join("globalTypes.d.luau");
				let alt_types = bin_dir.parent().map(|p| p.join("globalTypes.d.luau"));
				let found_types = if types_path.is_file() {
					Some(types_path)
				} else {
					alt_types.filter(|p| p.is_file())
				};

				let res = json!({
					"ok": lsp_path.is_file() && found_types.is_some(),
					"binDir": bin_dir.to_string_lossy(),
					"luauLspInstalled": lsp_path.is_file(),
					"luauLsp": lsp_path.is_file().then(|| lsp_path.to_string_lossy().to_string()),
					"globalTypesInstalled": found_types.is_some(),
					"globalTypes": found_types.map(|p| p.to_string_lossy().to_string()),
				});

				if Cli::json() {
					println!("{}", serde_json::to_string_pretty(&res)?);
				} else {
					argon_info!(
						"Toolchain dir: {} | luau-lsp: {} | globalTypes.d.luau: {}",
						bin_dir.display().to_string().bold(),
						if res["luauLspInstalled"].as_bool().unwrap_or(false) {
							"installed"
						} else {
							"missing"
						},
						if res["globalTypesInstalled"].as_bool().unwrap_or(false) {
							"installed"
						} else {
							"missing"
						},
					);
				}
				Ok(())
			}
		}
	}
}

pub fn install_toolchain(dir_override: Option<PathBuf>, force: bool) -> Result<Value> {
	let bin_dir = match dir_override {
		Some(d) => d,
		None => default_bin_dir()?,
	};
	fs::create_dir_all(&bin_dir).with_context(|| format!("Failed to create {}", bin_dir.display()))?;

	let client = reqwest::blocking::Client::builder()
		.user_agent(format!("polaris-cli/{}", env!("CARGO_PKG_VERSION")))
		.timeout(Duration::from_secs(120))
		.build()?;

	let lsp_dest = bin_dir.join(binary_filename());
	let mut downloaded_version: Option<String> = None;
	let mut lsp_downloaded = false;

	if force || !lsp_dest.is_file() {
		let asset_name = platform_asset_name()?;
		let (download_url, tag) = resolve_luau_lsp_download_url(&client, asset_name);
		downloaded_version = tag;

		if !Cli::json() {
			argon_info!("Downloading {} from {}...", asset_name.bold(), download_url);
		}

		let resp = client
			.get(&download_url)
			.send()
			.with_context(|| format!("Failed to download luau-lsp from {download_url}"))?;

		if !resp.status().is_success() {
			bail!(
				"Failed to download luau-lsp (HTTP {}) from {}",
				resp.status(),
				download_url
			);
		}

		let bytes = resp.bytes()?;
		let tmp_dir = std::env::temp_dir().join(format!("polaris_toolchain_{}", std::process::id()));
		let _ = fs::remove_dir_all(&tmp_dir);
		fs::create_dir_all(&tmp_dir)?;
		let zip_path = tmp_dir.join(asset_name);
		fs::write(&zip_path, &bytes)?;

		extract_zip(&zip_path, &tmp_dir)?;

		let extracted_bin = find_file_recursive(&tmp_dir, binary_filename()).ok_or_else(|| {
			anyhow::anyhow!(
				"Downloaded archive did not contain '{}' in {}",
				binary_filename(),
				tmp_dir.display()
			)
		})?;

		fs::copy(&extracted_bin, &lsp_dest)
			.with_context(|| format!("Failed to install {} to {}", binary_filename(), lsp_dest.display()))?;

		#[cfg(unix)]
		{
			use std::os::unix::fs::PermissionsExt;
			let mut perms = fs::metadata(&lsp_dest)?.permissions();
			perms.set_mode(0o755);
			fs::set_permissions(&lsp_dest, perms)?;
		}

		let _ = fs::remove_dir_all(&tmp_dir);
		lsp_downloaded = true;
	}

	let types_dest = bin_dir.join("globalTypes.d.luau");
	let mut types_downloaded = false;
	if force || !types_dest.is_file() {
		let mut last_err = String::new();
		let mut ok = false;
		for url in GLOBAL_TYPES_URLS {
			if !Cli::json() {
				argon_info!("Downloading Roblox globalTypes.d.luau from {}...", url);
			}
			match client.get(*url).send() {
				Ok(resp) if resp.status().is_success() => {
					let body = resp.bytes()?;
					if body.len() > 10_000 {
						fs::write(&types_dest, &body)?;
						types_downloaded = true;
						ok = true;
						break;
					} else {
						last_err = format!("Unexpectedly small response ({} bytes) from {url}", body.len());
					}
				}
				Ok(resp) => {
					last_err = format!("HTTP {} from {url}", resp.status());
				}
				Err(err) => {
					last_err = format!("{err} from {url}");
				}
			}
		}
		if !ok {
			argon_warn!("Failed to download globalTypes.d.luau: {last_err}");
		}
	}

	if types_dest.is_file() {
		let _ = ensure_modern_roblox_types(&types_dest);
	}

	Ok(json!({
		"ok": lsp_dest.is_file() && types_dest.is_file(),
		"binDir": bin_dir.to_string_lossy(),
		"luauLsp": lsp_dest.to_string_lossy(),
		"luauLspDownloaded": lsp_downloaded,
		"globalTypes": types_dest.is_file().then(|| types_dest.to_string_lossy().to_string()),
		"globalTypesDownloaded": types_downloaded,
		"version": downloaded_version,
	}))
}

fn resolve_luau_lsp_download_url(client: &reqwest::blocking::Client, asset_name: &str) -> (String, Option<String>) {
	if let Ok(resp) = client.get(LUAU_LSP_API_LATEST).send() {
		if resp.status().is_success() {
			if let Ok(json_val) = resp.json::<Value>() {
				let tag = json_val.get("tag_name").and_then(Value::as_str).map(str::to_owned);
				if let Some(assets) = json_val.get("assets").and_then(Value::as_array) {
					if let Some(url) = assets.iter().find_map(|a| {
						let name = a.get("name").and_then(Value::as_str)?;
						if name.eq_ignore_ascii_case(asset_name) {
							a.get("browser_download_url").and_then(Value::as_str).map(str::to_owned)
						} else {
							None
						}
					}) {
						return (url, tag);
					}
				}
			}
		}
	}

	(
		format!("https://github.com/JohnnyMorganz/luau-lsp/releases/latest/download/{asset_name}"),
		None,
	)
}

fn extract_zip(zip_path: &Path, dest_dir: &Path) -> Result<()> {
	// `tar -xf` handles .zip natively on Windows 10/11, macOS, and modern Linux (bsdtar)
	if let Ok(status) = Command::new("tar")
		.arg("-xf")
		.arg(zip_path)
		.arg("-C")
		.arg(dest_dir)
		.status()
	{
		if status.success() {
			return Ok(());
		}
	}

	#[cfg(target_os = "windows")]
	{
		let status = Command::new("powershell")
			.args([
				"-NoProfile",
				"-Command",
				&format!(
					"Expand-Archive -LiteralPath '{}' -DestinationPath '{}' -Force",
					zip_path.display().to_string().replace('\'', "''"),
					dest_dir.display().to_string().replace('\'', "''"),
				),
			])
			.status()?;
		if status.success() {
			return Ok(());
		}
		bail!(
			"Failed to extract {} using tar and PowerShell Expand-Archive",
			zip_path.display()
		);
	}

	#[cfg(not(target_os = "windows"))]
	{
		let status = Command::new("unzip")
			.arg("-o")
			.arg(zip_path)
			.arg("-d")
			.arg(dest_dir)
			.status()?;
		if status.success() {
			return Ok(());
		}
		bail!("Failed to extract {} using tar and unzip", zip_path.display());
	}
}

fn find_file_recursive(dir: &Path, filename: &str) -> Option<PathBuf> {
	let entries = fs::read_dir(dir).ok()?;
	for entry in entries.flatten() {
		let path = entry.path();
		if path.is_file() {
			if path
				.file_name()
				.and_then(|n| n.to_str())
				.is_some_and(|n| n.eq_ignore_ascii_case(filename))
			{
				return Some(path);
			}
		} else if path.is_dir() {
			if let Some(found) = find_file_recursive(&path, filename) {
				return Some(found);
			}
		}
	}
	None
}

/// Ensures recent Roblox `Enum.Font` members (such as `MontserratBold` and `BuilderSans*`)
/// exist inside `globalTypes.d.luau`'s `EnumFont_INTERNAL` declaration so `luau-lsp analyze`
/// does not emit false positives when upstream type definitions lag behind Roblox Studio.
pub fn ensure_modern_roblox_types(types_path: &Path) -> bool {
	const MODERN_FONTS: &[&str] = &[
		"Arimo",
		"ArimoBold",
		"BuilderSans",
		"BuilderSansMedium",
		"BuilderSansBold",
		"BuilderSansExtraBold",
		"FredokaOne",
		"Jura",
		"Kalam",
		"Merriweather",
		"Michroma",
		"Montserrat",
		"MontserratBold",
		"Nunito",
		"Oswald",
		"PatrickHand",
		"Roboto",
		"RobotoCondensed",
		"RobotoMono",
		"Sarpanch",
		"Silkscreen",
		"SpecialElite",
		"TitilliumWeb",
		"Ubuntu",
	];
	let Ok(content) = fs::read_to_string(types_path) else {
		return false;
	};
	let marker = "declare extern type EnumFont_INTERNAL extends Enum with";
	let Some(start) = content.find(marker) else {
		return false;
	};
	let body_start = start + marker.len();
	let Some(end_rel) = content[body_start..].find("\nend") else {
		return false;
	};
	let block = &content[body_start..body_start + end_rel];

	let mut additions = String::new();
	for font in MODERN_FONTS {
		let needle = format!("\t{font}: EnumFont");
		let needle_spaces = format!("  {font}: EnumFont");
		if !block.contains(&needle) && !block.contains(&needle_spaces) {
			additions.push_str(&format!("\n\t{font}: EnumFont"));
		}
	}
	if additions.is_empty() {
		return false;
	}

	let mut updated = String::with_capacity(content.len() + additions.len());
	updated.push_str(&content[..body_start + end_rel]);
	updated.push_str(&additions);
	updated.push_str(&content[body_start + end_rel..]);
	fs::write(types_path, updated).is_ok()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn patches_missing_modern_enum_fonts_idempotently() {
		let tmp = std::env::temp_dir().join(format!("polaris_types_test_{}.d.luau", std::process::id()));
		fs::write(
			&tmp,
			"declare extern type EnumFont extends EnumItem with end\ndeclare extern type EnumFont_INTERNAL extends Enum with\n\tAmaticSC: EnumFont\nend\n",
		)
		.unwrap();

		assert!(ensure_modern_roblox_types(&tmp));
		let patched = fs::read_to_string(&tmp).unwrap();
		assert!(patched.contains("\tMontserratBold: EnumFont"));
		assert!(patched.contains("\tBuilderSansBold: EnumFont"));

		// Second call is a no-op
		assert!(!ensure_modern_roblox_types(&tmp));
		let _ = fs::remove_file(&tmp);
	}
}
