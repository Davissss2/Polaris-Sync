use anyhow::Result;
use colored::Colorize;
use rbx_dom_weak::{types::Ref, Ustr, UstrMap};
use serde::{Deserialize, Serialize};
use std::{
	collections::{BTreeMap, HashMap},
	fs, mem,
	path::{Path, PathBuf},
};

use crate::{
	config::Config,
	core::{
		meta::{NodePath, SyncRule},
		tree::Tree,
	},
	ext::{PathExt, ResultExt},
	glob::Glob,
	plugin_target::PluginTarget,
	resolution::UnresolvedValue,
	util::serialize_json,
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ProjectPath {
	Required(PathBuf),
	Optional { optional: PathBuf },
}

impl ProjectPath {
	pub fn path(&self) -> &Path {
		match self {
			ProjectPath::Required(path) => path.as_ref(),
			ProjectPath::Optional { optional } => optional.as_ref(),
		}
	}
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProjectNode {
	#[serde(rename = "$className", skip_serializing_if = "Option::is_none")]
	pub class_name: Option<Ustr>,
	#[serde(rename = "$path", skip_serializing_if = "Option::is_none")]
	pub path: Option<ProjectPath>,
	#[serde(flatten)]
	pub tree: BTreeMap<String, ProjectNode>,

	#[serde(rename = "$properties", default, skip_serializing_if = "HashMap::is_empty")]
	pub properties: UstrMap<UnresolvedValue>,
	#[serde(rename = "$attributes", skip_serializing_if = "Option::is_none")]
	pub attributes: Option<UnresolvedValue>,
	#[serde(rename = "$tags", default, skip_serializing_if = "Vec::is_empty")]
	pub tags: Vec<String>,

	#[serde(
		rename = "$keepUnknowns",
		alias = "$ignoreUnknownInstances",
		default,
		skip_serializing_if = "Option::is_none"
	)]
	pub keep_unknowns: Option<bool>,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SyncbackSettings {
	#[serde(alias = "excludeGlobs", default, skip_serializing_if = "Vec::is_empty")]
	pub ignore_globs: Vec<Glob>,

	#[serde(alias = "skipInstanceNames", default, skip_serializing_if = "Vec::is_empty")]
	pub ignore_names: Vec<String>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub ignore_classes: Vec<String>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub ignore_properties: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Project {
	#[serde(default = "default_project_name")]
	pub name: String,
	#[serde(rename = "tree")]
	pub node: ProjectNode,

	#[serde(alias = "serveAddress", skip_serializing_if = "Option::is_none")]
	pub host: Option<String>,
	#[serde(alias = "servePort", skip_serializing_if = "Option::is_none")]
	pub port: Option<u16>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub game_id: Option<u64>,
	#[serde(alias = "servePlaceIds", default, skip_serializing_if = "Vec::is_empty")]
	pub place_ids: Vec<u64>,

	#[serde(alias = "globIgnorePaths", default, skip_serializing_if = "Vec::is_empty")]
	pub ignore_globs: Vec<Glob>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub sync_rules: Vec<SyncRule>,

	#[serde(skip_serializing_if = "Option::is_none")]
	pub syncback: Option<SyncbackSettings>,

	#[serde(alias = "emitLegacyScripts", skip_serializing_if = "Option::is_none")]
	pub legacy_scripts: Option<bool>,

	#[serde(skip)]
	pub path: PathBuf,
	#[serde(skip)]
	pub workspace_dir: PathBuf,
}

impl Project {
	pub fn load(project_path: &Path) -> Result<Self> {
		let clean_path = crate::util::strip_verbatim_prefix(project_path);
		let project = fs::read_to_string(&clean_path)?;
		let mut project: Project = serde_json::from_str(&project).with_desc(|| {
			format!(
				"Failed to parse project at {}",
				clean_path.display().to_string().bold()
			)
		})?;

		let workspace_dir = clean_path.get_parent();

		project.path = clean_path.clone();
		workspace_dir.clone_into(&mut project.workspace_dir);

		Ok(project)
	}

	pub fn save(&self, path: &Path) -> Result<()> {
		fs::write(path, serialize_json(self)?)?;

		Ok(())
	}

	pub fn reload(&mut self) -> Result<&Self> {
		let new = Self::load(&self.path)?;

		drop(mem::replace(self, new));

		Ok(self)
	}

	pub fn is_place(&self) -> bool {
		if let Some(class) = &self.node.class_name {
			class == "DataModel"
		} else {
			false
		}
	}

	/// Creates an in-memory live-only place project for inspecting/diagnosing any
	/// open Roblox Studio window without requiring a `default.project.json` on disk.
	pub fn live_only() -> Self {
		Self {
			name: String::from("Studio Live"),
			node: ProjectNode {
				class_name: Some(Ustr::from("DataModel")),
				keep_unknowns: Some(true),
				..ProjectNode::default()
			},
			host: None,
			port: None,
			game_id: None,
			place_ids: Vec::new(),
			ignore_globs: Vec::new(),
			sync_rules: Vec::new(),
			syncback: None,
			legacy_scripts: None,
			path: PathBuf::new(),
			workspace_dir: PathBuf::new(),
		}
	}

	pub fn has_place_binding(&self) -> bool {
		self.game_id.is_some() || !self.place_ids.is_empty()
	}

	/// Whether this project accepts an editor working on a given place. The
	/// plugin asks before applying anything; this is the second line, so the
	/// server itself refuses to serve a project that belongs somewhere else
	pub fn accepts_place(&self, place_id: Option<u64>, game_id: Option<u64>) -> Result<(), String> {
		check_place_binding(self.game_id, &self.place_ids, game_id, place_id)
	}

	/// Hard write/sync guard: refuses pushing or auto-syncing to any published
	/// Studio place (`placeId != 0` or `gameId != 0`) unless this project
	/// explicitly binds that place/game in `default.project.json`.
	/// Prevents cross-project overwrites when an unbound project is present.
	pub fn check_strict_place_binding(
		&self,
		editor_place_id: Option<u64>,
		editor_game_id: Option<u64>,
	) -> Result<(), (&'static str, String)> {
		if self.path.as_os_str().is_empty() {
			return Ok(());
		}
		let place = editor_place_id.filter(|&id| id != 0);
		let game = editor_game_id.filter(|&id| id != 0);
		if place.is_none() && game.is_none() {
			return Ok(());
		}
		if !self.has_place_binding() {
			let hint_id = place.unwrap_or(0);
			return Err((
				"E_UNBOUND_PLACE",
				format!(
					"Blocked cross-project sync/push: Studio is on published placeId={:?} gameId={:?}, but project '{}' has neither servePlaceIds/placeIds nor gameId bound in default.project.json. Run `polaris bind {} --from-studio` (or `--place-id {hint_id}`) first.",
					place,
					game,
					self.name,
					self.workspace_dir.display(),
				),
			));
		}
		self.accepts_place(place, game)
			.map_err(|reason| ("E_PLACE_MISMATCH", reason))
	}

	pub fn is_ts(&self) -> bool {
		for glob in &self.ignore_globs {
			if glob.matches("**/tsconfig.json") {
				return true;
			}

			if glob.matches("**/package.json") {
				return true;
			}
		}

		fn walk(node: &ProjectNode) -> bool {
			if node.path.as_ref().is_some_and(|p| p.path().ends_with("@rbxts")) {
				return true;
			}

			for node in node.tree.values() {
				if walk(node) {
					return true;
				}
			}

			false
		}

		walk(&self.node)
	}

	pub fn is_wally(&self) -> bool {
		fn walk(node: &ProjectNode) -> bool {
			if node.path.as_ref().is_some_and(|p| p.path() == Path::new("Packages")) {
				return true;
			}

			for node in node.tree.values() {
				if walk(node) {
					return true;
				}
			}

			false
		}

		walk(&self.node)
	}

	pub fn find_node_by_path(&mut self, node_path: &NodePath) -> Option<&mut ProjectNode> {
		let mut node = &mut self.node;

		for name in node_path.iter() {
			node = node.tree.get_mut(name)?;
		}

		Some(node)
	}
}

pub fn resolve(path: PathBuf) -> Result<PathBuf> {
	let path = path.resolve()?;

	if path.is_file() || path.get_name().ends_with(".project.json") {
		return Ok(path);
	}

	if Config::new().smart_paths {
		let path = path.with_file_name(path.get_name().to_owned() + ".project.json");

		if path.exists() {
			return Ok(path);
		}
	}

	let default_project = path.join("default.project.json");

	if default_project.exists() {
		return Ok(default_project);
	}

	let glob = path.clone().join("*.project.json");

	if let Some(path) = Glob::from_path(&glob)?.first() {
		Ok(path)
	} else {
		Ok(default_project)
	}
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectDetails {
	version: String,
	name: String,
	game_id: Option<u64>,
	place_ids: Vec<u64>,
	root_refs: Vec<Ref>,
	#[serde(default)]
	scripts_only: bool,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	live_only: bool,
	#[serde(default)]
	occupied: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	connected_client: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	plugin_target: Option<PluginTarget>,
	/// Server-enforced initial sync policy on Studio connect:
	/// `"studio-first"` (default), `"none"`, or `"disk-first"`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	initial_sync_mode: Option<String>,
	/// Whether `.polaris/sync-baseline.json` exists for this project.
	#[serde(default)]
	has_baseline: bool,
	/// True when `--scripts-only` has no recorded baseline yet and requires an explicit initial `pull`.
	#[serde(default)]
	requires_initial_pull: bool,
}

/// Compares what a project says it belongs to with what the editor reports.
/// A side that says nothing (an editor that predates this check) is let
/// through, so old plugins keep working; a mismatch is always refused
pub fn check_place_binding(
	project_game_id: Option<u64>,
	project_place_ids: &[u64],
	editor_game_id: Option<u64>,
	editor_place_id: Option<u64>,
) -> Result<(), String> {
	if let (Some(expected), Some(actual)) = (project_game_id, editor_game_id) {
		if expected != actual {
			return Err(format!(
				"This project belongs to game {expected}, but Studio is on game {actual}"
			));
		}
	}

	if let Some(actual) = editor_place_id {
		if !project_place_ids.is_empty() && !project_place_ids.contains(&actual) {
			let places = project_place_ids
				.iter()
				.map(u64::to_string)
				.collect::<Vec<String>>()
				.join(", ");

			return Err(format!(
				"This project is bound to place {places}, but Studio is on place {actual}"
			));
		}
	}

	Ok(())
}

impl ProjectDetails {
	pub fn from_project(project: &Project, tree: &Tree) -> Self {
		Self {
			version: env!("CARGO_PKG_VERSION").to_owned(),

			name: project.name.clone(),
			game_id: project.game_id,
			place_ids: project.place_ids.clone(),

			root_refs: if project.is_place() {
				tree.place_root_refs().to_owned()
			} else {
				vec![tree.root_ref()]
			},
			scripts_only: false,
			live_only: false,
			occupied: false,
			connected_client: None,
			plugin_target: None,
			initial_sync_mode: Some(String::from("studio-first")),
			has_baseline: false,
			requires_initial_pull: false,
		}
	}

	pub fn with_scripts_only(mut self, scripts_only: bool) -> Self {
		self.scripts_only = scripts_only;
		self
	}

	pub fn with_initial_sync(mut self, mode: impl Into<String>, has_baseline: bool) -> Self {
		let mode_str = mode.into();
		self.requires_initial_pull = self.scripts_only && !has_baseline && mode_str != "disk-first";
		self.initial_sync_mode = Some(mode_str);
		self.has_baseline = has_baseline;
		self
	}

	pub fn with_live_only(mut self, live_only: bool) -> Self {
		self.live_only = live_only;
		self
	}

	pub fn with_occupancy(mut self, occupied: bool, connected_client: Option<String>) -> Self {
		self.occupied = occupied;
		self.connected_client = connected_client;
		self
	}

	pub fn with_plugin_target(mut self, plugin_target: Option<PluginTarget>) -> Self {
		self.plugin_target = plugin_target;
		self
	}
}

fn default_project_name() -> String {
	String::from("default")
}

#[cfg(test)]
mod tests {
	use super::*;

	fn sample_project(game_id: Option<u64>, place_ids: Vec<u64>) -> Project {
		Project {
			name: String::from("AnimeLegends"),
			node: ProjectNode {
				class_name: Some(Ustr::from("DataModel")),
				..ProjectNode::default()
			},
			host: None,
			port: None,
			game_id,
			place_ids,
			ignore_globs: Vec::new(),
			sync_rules: Vec::new(),
			syncback: None,
			legacy_scripts: None,
			path: PathBuf::from("games/AnimeLegends/default.project.json"),
			workspace_dir: PathBuf::from("games/AnimeLegends"),
		}
	}

	#[test]
	fn strict_place_binding_blocks_unbound_published_place() {
		let unbound = sample_project(None, vec![]);
		let err = unbound
			.check_strict_place_binding(Some(132206999939126), Some(10781951102))
			.unwrap_err();
		assert_eq!(err.0, "E_UNBOUND_PLACE");
		assert!(err.1.contains("polaris bind"));

		// Local unpublished .rbxl (placeId=0, gameId=0) still allowed
		assert!(unbound.check_strict_place_binding(None, None).is_ok());
		assert!(unbound.check_strict_place_binding(Some(0), Some(0)).is_ok());
	}

	#[test]
	fn strict_place_binding_enforces_exact_match_and_allows_bound_place() {
		let bound = sample_project(Some(10781951102), vec![132206999939126]);
		assert!(bound
			.check_strict_place_binding(Some(132206999939126), Some(10781951102))
			.is_ok());

		let mismatch = bound
			.check_strict_place_binding(Some(77185698423615), Some(999999))
			.unwrap_err();
		assert_eq!(mismatch.0, "E_PLACE_MISMATCH");
	}
}
