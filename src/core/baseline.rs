//! Per-project script SHA-256 sync baseline (`.polaris/sync-baseline.json`) and
//! deterministic remote Studio drift detection.
//!
//! Protects Roblox Studio (especially Team Create places) from being overwritten
//! by stale local scripts during `polaris push`, `polaris ship`, or live
//! `polaris serve` file-watcher edits.

use anyhow::{Context, Result};
use log::warn;
use serde::{Deserialize, Serialize};
use std::{
	collections::BTreeMap,
	fs,
	path::{Path, PathBuf},
	time::{SystemTime, UNIX_EPOCH},
};

pub const BASELINE_VERSION: u32 = 1;
pub const BASELINE_DIR_NAME: &str = ".polaris";
pub const BASELINE_FILE_NAME: &str = "sync-baseline.json";

fn default_version() -> u32 {
	BASELINE_VERSION
}

fn now_unix_secs() -> u64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.unwrap_or_default()
		.as_secs()
}

/// Normalizes a project-relative script path to forward slashes without leading `./`.
pub fn normalize_script_path(path: &str) -> String {
	let replaced = path.replace('\\', "/");
	replaced
		.strip_prefix("./")
		.unwrap_or(&replaced)
		.trim_start_matches('/')
		.to_owned()
}

/// Normalizes a Roblox DataModel instance path (strips optional leading `game.`).
pub fn normalize_instance_path(path: &str) -> String {
	path.strip_prefix("game.").unwrap_or(path).to_owned()
}

/// Returns `<workspace_dir>/.polaris/sync-baseline.json`.
pub fn baseline_path(workspace_dir: &Path) -> PathBuf {
	workspace_dir.join(BASELINE_DIR_NAME).join(BASELINE_FILE_NAME)
}

/// Checks whether a baseline file exists on disk for the project.
pub fn exists(workspace_dir: &Path) -> bool {
	baseline_path(workspace_dir).is_file()
}

/// Persisted snapshot of script SHA-256 hashes from the last verified `pull`,
/// `push`, `sync-file`, or watcher sync.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SyncBaseline {
	#[serde(default = "default_version")]
	pub version: u32,
	#[serde(default)]
	pub updated_at: u64,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub source: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub place_id: Option<u64>,
	/// Map of project-relative script path (`src/.../Foo.luau`) -> normalized SHA-256 hex.
	#[serde(default)]
	pub scripts: BTreeMap<String, String>,
	/// Optional reverse map: Roblox DataModel path (`ServerScriptService.Foo`) -> scriptPath.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub instance_paths: BTreeMap<String, String>,
}

impl SyncBaseline {
	pub fn new(source: impl Into<String>, place_id: Option<u64>) -> Self {
		Self {
			version: BASELINE_VERSION,
			updated_at: now_unix_secs(),
			source: Some(source.into()),
			place_id,
			scripts: BTreeMap::new(),
			instance_paths: BTreeMap::new(),
		}
	}

	pub fn touch(&mut self, source: impl Into<String>, place_id: Option<u64>) {
		self.version = BASELINE_VERSION;
		self.updated_at = now_unix_secs();
		self.source = Some(source.into());
		if place_id.is_some() {
			self.place_id = place_id;
		}
	}

	pub fn get_sha(&self, file: &str) -> Option<&str> {
		let key = normalize_script_path(file);
		self.scripts.get(&key).map(String::as_str)
	}

	pub fn file_for_instance(&self, instance_path: &str) -> Option<&str> {
		let key = normalize_instance_path(instance_path);
		self.instance_paths.get(&key).map(String::as_str)
	}

	pub fn get_sha_by_file_or_instance(&self, file: Option<&str>, instance_path: &str) -> Option<&str> {
		if let Some(f) = file {
			if let Some(sha) = self.get_sha(f) {
				return Some(sha);
			}
		}
		if let Some(mapped_file) = self.file_for_instance(instance_path) {
			return self.get_sha(mapped_file);
		}
		None
	}

	pub fn upsert(&mut self, file: &str, instance_path: Option<&str>, sha: &str) {
		let norm_file = normalize_script_path(file);
		self.scripts.insert(norm_file.clone(), sha.to_owned());
		if let Some(inst) = instance_path {
			let norm_inst = normalize_instance_path(inst);
			if !norm_inst.is_empty() {
				self.instance_paths.insert(norm_inst, norm_file);
			}
		}
	}

	pub fn remove_file(&mut self, file: &str) {
		let norm_file = normalize_script_path(file);
		self.scripts.remove(&norm_file);
		self.instance_paths.retain(|_, v| v != &norm_file);
	}
}

/// Loads `.polaris/sync-baseline.json` if present and valid.
pub fn load(workspace_dir: &Path) -> Option<SyncBaseline> {
	let path = baseline_path(workspace_dir);
	if !path.is_file() {
		return None;
	}
	match fs::read_to_string(&path) {
		Ok(raw) => match serde_json::from_str::<SyncBaseline>(&raw) {
			Ok(mut parsed) => {
				// Normalize any Windows separators in externally edited files
				let normalized_scripts: BTreeMap<String, String> = parsed
					.scripts
					.into_iter()
					.map(|(k, v)| (normalize_script_path(&k), v))
					.collect();
				let normalized_instances: BTreeMap<String, String> = parsed
					.instance_paths
					.into_iter()
					.map(|(k, v)| (normalize_instance_path(&k), normalize_script_path(&v)))
					.collect();
				parsed.scripts = normalized_scripts;
				parsed.instance_paths = normalized_instances;
				Some(parsed)
			}
			Err(err) => {
				warn!("Ignoring corrupt sync baseline {}: {err}", path.display());
				None
			}
		},
		Err(err) => {
			warn!("Failed to read sync baseline {}: {err}", path.display());
			None
		}
	}
}

/// Atomically persists `.polaris/sync-baseline.json`.
pub fn save(workspace_dir: &Path, baseline: &SyncBaseline) -> Result<()> {
	let path = baseline_path(workspace_dir);
	if let Some(parent) = path.parent() {
		fs::create_dir_all(parent).with_context(|| format!("create baseline dir {}", parent.display()))?;
	}
	let json = serde_json::to_string_pretty(baseline).context("serialize sync baseline")?;
	let tmp = path.with_extension("json.tmp");
	fs::write(&tmp, &json).with_context(|| format!("write temp baseline {}", tmp.display()))?;
	if fs::rename(&tmp, &path).is_err() {
		// Windows rename fails if destination exists and is temporarily held; overwrite directly
		fs::write(&path, &json).with_context(|| format!("write sync baseline {}", path.display()))?;
		let _ = fs::remove_file(&tmp);
	}
	Ok(())
}

/// Describes a single script whose Studio state has drifted from the last synced baseline.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DriftedScript {
	pub file: String,
	pub instance_path: String,
	pub reason: String,
	pub studio_sha: Option<String>,
	pub disk_sha: Option<String>,
	pub baseline_sha: Option<String>,
}

/// Evaluates whether pushing/applying local disk state for a script would overwrite
/// newer remote Studio changes compared against the recorded baseline.
///
/// Rules:
/// - Identical `studio_sha == disk_sha`: never drifted (no-op).
/// - Both present and different:
///   - `baseline_sha == Some(studio_sha)`: Studio untouched since baseline -> SAFE.
///   - `baseline_sha == Some(other)`: Studio changed since baseline AND differs from disk -> DRIFT.
///   - `baseline_sha == None`: No baseline exists while Studio already differs -> DRIFT.
/// - Present on disk, missing in Studio:
///   - `baseline_sha == None`: New local script -> SAFE.
///   - `baseline_sha == Some(_)`: Deleted remotely in Studio since baseline -> DRIFT.
/// - Deleted on disk, still present in Studio:
///   - `baseline_sha == Some(studio_sha)`: Studio untouched since baseline -> SAFE.
///   - Otherwise: Studio modified or untracked -> DRIFT.
pub fn check_script_drift(
	file: &str,
	instance_path: &str,
	disk_sha: Option<&str>,
	studio_sha: Option<&str>,
	baseline_sha: Option<&str>,
) -> Option<DriftedScript> {
	if disk_sha == studio_sha {
		return None;
	}

	let norm_file = normalize_script_path(file);
	let norm_inst = normalize_instance_path(instance_path);

	let reason = match (disk_sha, studio_sha) {
		(Some(_), Some(studio)) => {
			if baseline_sha == Some(studio) {
				return None;
			}
			if baseline_sha.is_some() {
				"studio_modified_since_baseline"
			} else {
				"studio_differs_without_baseline"
			}
		}
		(Some(_), None) => {
			if baseline_sha.is_none() {
				return None;
			}
			"studio_deleted_since_baseline"
		}
		(None, Some(studio)) => {
			if baseline_sha == Some(studio) {
				return None;
			}
			if baseline_sha.is_some() {
				"studio_modified_since_baseline"
			} else {
				"studio_differs_without_baseline"
			}
		}
		(None, None) => return None,
	};

	Some(DriftedScript {
		file: norm_file,
		instance_path: norm_inst,
		reason: String::from(reason),
		studio_sha: studio_sha.map(str::to_owned),
		disk_sha: disk_sha.map(str::to_owned),
		baseline_sha: baseline_sha.map(str::to_owned),
	})
}

/// Structured script diff entry returned by `polaris diff --scripts-only --json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DiffScriptChange {
	pub file: Option<String>,
	pub instance_path: String,
	/// One of `"studio_only"`, `"disk_only"`, or `"modified"`.
	pub kind: String,
	pub studio_sha: Option<String>,
	pub disk_sha: Option<String>,
	pub baseline_sha: Option<String>,
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn drift_check_allows_clean_local_edit_when_studio_matches_baseline() {
		let drift = check_script_drift(
			"src/Server/Main.server.luau",
			"ServerScriptService.Main",
			Some("disk_v2"),
			Some("base_v1"),
			Some("base_v1"),
		);
		assert!(drift.is_none());
	}

	#[test]
	fn drift_check_blocks_when_studio_changed_since_baseline_and_differs_from_disk() {
		let drift = check_script_drift(
			"src/Server/Main.server.luau",
			"ServerScriptService.Main",
			Some("disk_v2"),
			Some("studio_team_v3"),
			Some("base_v1"),
		)
		.expect("expected drift");
		assert_eq!(drift.reason, "studio_modified_since_baseline");
		assert_eq!(drift.studio_sha.as_deref(), Some("studio_team_v3"));
		assert_eq!(drift.disk_sha.as_deref(), Some("disk_v2"));
		assert_eq!(drift.baseline_sha.as_deref(), Some("base_v1"));
	}

	#[test]
	fn drift_check_allows_when_studio_and_disk_converged_to_same_sha() {
		let drift = check_script_drift(
			"src/Server/Main.server.luau",
			"ServerScriptService.Main",
			Some("same_v3"),
			Some("same_v3"),
			Some("base_v1"),
		);
		assert!(drift.is_none());
	}

	#[test]
	fn drift_check_allows_brand_new_local_script_without_baseline() {
		let drift = check_script_drift(
			"src/Server/NewFeature.server.luau",
			"ServerScriptService.NewFeature",
			Some("disk_v1"),
			None,
			None,
		);
		assert!(drift.is_none());
	}

	#[test]
	fn drift_check_blocks_existing_studio_script_when_no_baseline_and_differs() {
		let drift = check_script_drift(
			"src/Server/Main.server.luau",
			"ServerScriptService.Main",
			Some("stale_disk"),
			Some("live_studio"),
			None,
		)
		.expect("expected drift without baseline");
		assert_eq!(drift.reason, "studio_differs_without_baseline");
	}

	#[test]
	fn drift_check_blocks_when_script_deleted_in_studio_since_baseline() {
		let drift = check_script_drift(
			"src/Server/Removed.server.luau",
			"ServerScriptService.Removed",
			Some("disk_v1"),
			None,
			Some("base_v1"),
		)
		.expect("expected remote deletion drift");
		assert_eq!(drift.reason, "studio_deleted_since_baseline");
	}

	#[test]
	fn baseline_roundtrips_on_disk() {
		let dir = std::env::temp_dir().join(format!("polaris_baseline_test_{}", std::process::id()));
		let _ = fs::remove_dir_all(&dir);
		fs::create_dir_all(&dir).unwrap();

		let mut b = SyncBaseline::new("pull", Some(12345));
		b.upsert(
			"src\\Server\\Main.server.luau",
			Some("game.ServerScriptService.Main"),
			"aaa111",
		);
		save(&dir, &b).unwrap();

		assert!(exists(&dir));
		let loaded = load(&dir).expect("baseline should load");
		assert_eq!(loaded.get_sha("src/Server/Main.server.luau"), Some("aaa111"));
		assert_eq!(
			loaded.file_for_instance("ServerScriptService.Main"),
			Some("src/Server/Main.server.luau")
		);
		assert_eq!(loaded.place_id, Some(12345));

		let _ = fs::remove_dir_all(&dir);
	}
}
