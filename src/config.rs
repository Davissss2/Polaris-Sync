use anyhow::Result;
use colored::Colorize;
use config_derive::{Get, Iter, Set, Val};
use documented::DocumentedFields;
use lazy_static::lazy_static;
use log::{debug, info};
use optfield::optfield;
use serde::{ser::SerializeMap, Deserialize, Serialize, Serializer};
use std::{
	env,
	fmt::{self, Debug, Display, Formatter},
	fs,
	path::{Path, PathBuf},
	sync::{RwLock, RwLockReadGuard, RwLockWriteGuard},
};
use toml;

use crate::{argon_error, logger::Table, util};

lazy_static! {
	static ref CONFIG: RwLock<Config> = RwLock::new(Config::default());
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub enum ConfigKind {
	#[default]
	Default,
	Global(PathBuf),
	Workspace(PathBuf),
}

#[optfield(OptConfig, merge_fn, attrs = (derive(Deserialize)))]
#[derive(Debug, Clone, Deserialize, DocumentedFields, Val, Iter, Get, Set)]
pub struct Config {
	/// Default server host name
	pub host: String,
	/// Default server port number
	pub port: u16,
	/// Default project template (game, place, model, etc.)
	pub template: String,
	/// Default project license (SPDX identifier)
	pub license: String,
	/// Include documentation in the project (README, CHANGELOG, etc.)
	pub include_docs: bool,
	/// Use Git for source control
	pub use_git: bool,
	/// Use Wally for package management
	pub use_wally: bool,
	/// Use selene for codebase linting
	pub use_selene: bool,

	/// Run Polaris asynchronously, freeing up the terminal
	pub run_async: bool,
	/// Scan for the first available port if selected one is in use
	pub scan_ports: bool,
	/// Automatically detect project type
	pub detect_project: bool,
	/// Use smart path resolver when running commands
	pub smart_paths: bool,
	/// Always run commands with sourcemap generation
	pub with_sourcemap: bool,
	/// Build using XML format by default
	pub build_xml: bool,

	/// Use Rojo namespace by default
	pub rojo_mode: bool,
	/// Use roblox-ts by default
	pub ts_mode: bool,

	/// Automatically rename corrupted instances when syncing back
	pub rename_instances: bool,
	/// Keep duplicate instances (by adding UUID suffixes) when syncing back
	pub keep_duplicates: bool,
	/// Move files to the bin instead of deleting them (two-way sync)
	pub move_to_bin: bool,
	/// Number of changes allowed before prompting user for confirmation
	pub changes_threshold: usize,
	/// Maximum number of unsynced changes before showing a warning
	pub max_unsynced_changes: usize,

	/// Use .lua file extension instead of .luau when writing scripts
	pub lua_extension: bool,
	/// Ignore line endings when reading files to avoid script diffs
	pub ignore_line_endings: bool,
	/// Sync only script instances (leaves Studio UI, MeshParts, Audio untouched)
	pub scripts_only: bool,
	/// Validate Luau syntax before pushing script changes to Studio
	pub validate_luau: bool,
	/// Package manager to use when running roblox-ts scripts (npm, bun, etc.)
	pub package_manager: String,

	#[serde(skip)]
	/// Internal
	kind: ConfigKind,
}

impl Default for Config {
	fn default() -> Self {
		Self {
			host: String::from("localhost"),
			port: 8000,
			template: String::from("game"),
			license: String::from("Apache-2.0"),
			include_docs: false,
			use_git: true,
			use_wally: false,
			use_selene: false,

			run_async: false,
			scan_ports: true,
			detect_project: true,
			smart_paths: false,
			with_sourcemap: false,
			build_xml: false,

			rojo_mode: true,
			ts_mode: false,

			rename_instances: true,
			keep_duplicates: false,
			move_to_bin: true,
			changes_threshold: 5,
			max_unsynced_changes: 10,

			lua_extension: false,
			ignore_line_endings: true,
			scripts_only: false,
			validate_luau: true,
			package_manager: String::from("npm"),

			kind: ConfigKind::default(),
		}
	}
}

impl ConfigKind {
	pub fn path(&self) -> Option<&Path> {
		match self {
			Self::Default => None,
			Self::Global(path) | Self::Workspace(path) => Some(path),
		}
	}
}

impl Config {
	pub fn new() -> RwLockReadGuard<'static, Self> {
		CONFIG.read().unwrap()
	}

	pub fn new_mut() -> RwLockWriteGuard<'static, Self> {
		CONFIG.try_write().expect("Failed to acquire write lock on config")
	}

	pub fn load() -> Result<ConfigKind> {
		let mut config = Self::default();

		let config_kind = || -> Result<ConfigKind> {
			let workspace_config = Self::workspace_config_path(&env::current_dir()?);
			let global_config = util::get_data_dir()?.join("config.toml");

			let kind = if workspace_config.exists() {
				ConfigKind::Workspace(workspace_config)
			} else if global_config.exists() {
				ConfigKind::Global(global_config)
			} else {
				ConfigKind::Default
			};

			if let Some(path) = kind.path() {
				config.merge_opt(toml::from_str(&fs::read_to_string(path)?)?);
			}

			config.kind = kind.clone();

			Ok(kind)
		}();

		*CONFIG.write().unwrap() = config;

		config_kind
	}

	pub fn load_virtual(kind: ConfigKind) -> Result<()> {
		let kind = match kind {
			ConfigKind::Default => ConfigKind::Global(util::get_data_dir()?.join("config.toml")),
			_ => kind,
		};

		if kind.path().unwrap().exists() {
			Self::load_specific(kind);
		} else {
			*CONFIG.write().unwrap() = Config {
				kind,
				..Default::default()
			};
		}

		Ok(())
	}

	pub fn load_workspace(path: &Path) {
		Self::load_specific(ConfigKind::Workspace(Self::workspace_config_path(path)))
	}

	/// Returns the workspace config path, preferring the new name
	/// and falling back to `argon.toml` for existing projects
	pub fn workspace_config_path(dir: &Path) -> PathBuf {
		let config = dir.join("polaris.toml");

		if config.exists() || !dir.join("argon.toml").exists() {
			config
		} else {
			dir.join("argon.toml")
		}
	}

	/// Reads `scripts_only` from `<dir>/polaris.toml` (or `argon.toml`) without
	/// mutating the global `CONFIG` singleton.
	pub fn project_scripts_only(dir: &Path) -> Option<bool> {
		let path = Self::workspace_config_path(dir);
		let raw = fs::read_to_string(path).ok()?;
		let parsed: OptConfig = toml::from_str(&raw).ok()?;
		parsed.scripts_only
	}

	#[inline]
	fn load_specific(kind: ConfigKind) {
		if CONFIG.read().unwrap().kind == kind {
			debug!("{kind} config file already loaded");
			return;
		}

		let path = kind.path().unwrap();

		if !path.exists() {
			debug!("{kind} config file not found");
			return;
		}

		let mut config = Self::default();

		let load_result = || -> Result<()> {
			config.merge_opt(toml::from_str(&fs::read_to_string(path)?)?);

			config.kind = match kind {
				ConfigKind::Global(_) => ConfigKind::Global(path.to_owned()),
				ConfigKind::Workspace(_) => ConfigKind::Workspace(path.to_owned()),
				_ => ConfigKind::Default,
			};

			*CONFIG.write().unwrap() = config;

			Ok(())
		}();

		match load_result {
			Ok(()) => info!("{kind} config file loaded"),
			Err(err) => {
				argon_error!("Failed to load {} config file: {}", kind.to_string().bold(), err);
			}
		}
	}

	pub fn save(&self, path: &Path) -> Result<()> {
		fs::write(path, toml::to_string(self)?)?;

		Ok(())
	}

	pub fn has_setting(&self, setting: &str) -> bool {
		self.get(setting).is_some()
	}

	pub fn list(&self) -> Table {
		let defaults = Self::default();
		let mut table = Table::new();
		let defaults_only = self == &defaults;

		if defaults_only {
			table.set_header(vec!["Setting", "Default", "Description"]);
		} else {
			table.set_header(vec!["Setting", "Default", "Current", "Description"]);
		}

		for (setting, default) in &defaults {
			if let Ok(doc) = Self::get_field_docs(setting) {
				if defaults_only {
					table.add_row(vec![setting.to_owned(), default.to_string(), doc.trim().to_owned()]);
				} else {
					let default = default.to_string();
					let mut current = self.get(setting).map(|v| v.to_string()).unwrap();

					if current == default {
						current = String::new();
					}

					table.add_row(vec![setting.to_owned(), default, current, doc.trim().to_owned()]);
				}
			}
		}

		table
	}

	pub fn kind(&self) -> &ConfigKind {
		&self.kind
	}
}

impl Display for ConfigKind {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		write!(
			f,
			"{}",
			match self {
				Self::Default => "Default",
				Self::Global(_) => "Global",
				Self::Workspace(_) => "Workspace",
			}
		)
	}
}

impl PartialEq for Config {
	fn eq(&self, other: &Self) -> bool {
		for (k, v) in self {
			if other.get(k) != Some(v) {
				return false;
			}
		}

		true
	}
}

impl Serialize for Config {
	fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
	where
		S: Serializer,
	{
		let mut map = serializer.serialize_map(None)?;
		let defaults = Self::default();

		for (k, v) in self {
			if v == defaults.get(k).unwrap() {
				continue;
			}

			map.serialize_entry(&k, &v)?;
		}

		map.end()
	}
}

/// Optional `[lint]` table inside `polaris.toml` for project-wide trap suppression and rig profile.
/// Example:
/// ```toml
/// [lint]
/// rig = "R6"
/// ignore = ["trap-billboardgui-on-npc"]
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct LintConfig {
	#[serde(default)]
	pub ignore: Vec<String>,
	#[serde(default)]
	pub rig: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct LintConfigWrapper {
	#[serde(default)]
	lint: LintConfig,
}

/// Loads `[lint]` settings from `polaris.toml` in `dir` (and optional parent workspace `polaris.toml`).
pub fn load_lint_config(dir: &Path) -> LintConfig {
	let mut merged = LintConfig::default();
	let mut candidates: Vec<PathBuf> = Vec::new();
	let mut cur = Some(dir);
	for _ in 0..=3 {
		let Some(d) = cur else {
			break;
		};
		let cfg_path = Config::workspace_config_path(d);
		if cfg_path.is_file() {
			candidates.push(cfg_path);
		}
		cur = d.parent();
	}
	// Apply outermost -> innermost so project-local `rig` overrides workspace default
	candidates.reverse();
	for path in candidates {
		if let Ok(raw) = fs::read_to_string(&path) {
			if let Ok(parsed) = toml::from_str::<LintConfigWrapper>(&raw) {
				for rule in parsed.lint.ignore {
					if !merged.ignore.iter().any(|r| r.eq_ignore_ascii_case(&rule)) {
						merged.ignore.push(rule);
					}
				}
				if parsed.lint.rig.is_some() {
					merged.rig = parsed.lint.rig;
				}
			}
		}
	}
	merged
}

#[cfg(test)]
mod lint_config_tests {
	use super::*;

	#[test]
	fn loads_lint_table_from_polaris_toml_without_breaking_opt_config() {
		let dir = std::env::temp_dir().join(format!("polaris_lint_cfg_{}", std::process::id()));
		let _ = fs::remove_dir_all(&dir);
		fs::create_dir_all(&dir).unwrap();
		let toml_text = r#"
scripts_only = true

[lint]
rig = "R6"
ignore = ["trap-billboardgui-on-npc"]
"#;
		fs::write(dir.join("polaris.toml"), toml_text).unwrap();

		// OptConfig must ignore unknown `[lint]` table cleanly
		let opt: OptConfig = toml::from_str(toml_text).unwrap();
		assert_eq!(opt.scripts_only, Some(true));

		let lint = load_lint_config(&dir);
		assert_eq!(lint.rig.as_deref(), Some("R6"));
		assert_eq!(lint.ignore, vec!["trap-billboardgui-on-npc"]);

		let _ = fs::remove_dir_all(&dir);
	}
}
