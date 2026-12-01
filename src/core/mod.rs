use anyhow::{bail, Result};
use log::trace;
use rbx_dom_weak::{
	types::{Ref, Variant},
	ustr, Ustr,
};
use serde::Serialize;
use snapshot::AddedSnapshot;
use std::{
	fs::File,
	io::BufWriter,
	path::{Path, PathBuf},
	sync::{
		atomic::{AtomicBool, Ordering},
		Arc, Mutex, MutexGuard,
	},
};

use self::{
	changes::Changes,
	consent::Consent,
	meta::{Meta, SourceEntry},
	processor::{read, Processor},
	queue::Queue,
	rpc::RpcBroker,
	tree::Tree,
};
use crate::{
	config::Config,
	core::snapshot::Snapshot,
	lock,
	luau_check::{self, SyntaxIssue},
	middleware::new_snapshot,
	project::Project,
	util,
	vfs::Vfs,
};

pub mod changes;
pub mod consent;
pub mod hash;
pub mod helpers;
pub mod meta;
pub mod processor;
pub mod queue;
pub mod rpc;
pub mod snapshot;
pub mod tree;

pub struct Core {
	project: Arc<Mutex<Project>>,
	tree: Arc<Mutex<Tree>>,
	queue: Arc<Queue>,
	processor: Arc<Processor>,
	consent: Arc<Consent>,
	rpc: Arc<RpcBroker>,
	/// Place the last editor that subscribed (or tried to) was on
	place: Mutex<Option<u64>>,
	/// Game (Universe) ID reported by Studio
	game_id: Mutex<Option<u64>>,
	/// Last Studio execution state reported (`edit` or `play`)
	studio_mode: Mutex<String>,
	/// Whether Studio reported an active Team Create session
	team_create: AtomicBool,
	/// Whether this session restricts sync to scripts only
	scripts_only: Arc<AtomicBool>,
	/// Whether Luau syntax validation blocks broken scripts before push
	validate_luau: Arc<AtomicBool>,
	/// Latest Luau syntax errors preventing sync
	validation_errors: Arc<Mutex<Vec<SyntaxIssue>>>,
	vfs: Arc<Vfs>,
}

impl Core {
	#[profiling::function]
	pub fn new(project: Project, watch: bool) -> Result<Self> {
		let config = Config::new();
		Self::new_with_options(project, watch, config.scripts_only, config.validate_luau)
	}

	#[profiling::function]
	pub fn new_with_options(project: Project, watch: bool, scripts_only: bool, validate_luau: bool) -> Result<Self> {
		profiling::start_frame!();

		trace!("Initializing VFS");

		let vfs = Vfs::new(watch);

		trace!("Snapshotting root project");

		let meta = Meta::from_project(&project);
		let snapshot = new_snapshot(&project.path, &meta.context, &vfs)?.expect(
			"Failed to snapshot root project. \
		Note that projects cannot be empty. \
		If you are using custom sync rules make sure you have one with the `Project` type. \
		Otherwise, this is a bug.",
		);

		trace!("Building Tree and Queue");

		let vfs = Arc::new(vfs);
		let tree = Arc::new(Mutex::new(Tree::new(snapshot)));
		let queue = Arc::new(Queue::new());
		let consent = Arc::new(Consent::new());
		let rpc = Arc::new(RpcBroker::new());
		let scripts_only = Arc::new(AtomicBool::new(scripts_only));
		let validate_luau = Arc::new(AtomicBool::new(validate_luau));
		let validation_errors = Arc::new(Mutex::new(Vec::new()));

		trace!("Starting Processor");

		let project = Arc::new(Mutex::new(project));
		let processor = Arc::new(Processor::new(
			queue.clone(),
			tree.clone(),
			vfs.clone(),
			project.clone(),
			scripts_only.clone(),
			validate_luau.clone(),
			validation_errors.clone(),
		));

		trace!("Core initialized successfully!");

		Ok(Core {
			project,
			tree,
			queue,
			processor,
			consent,
			rpc,
			place: Mutex::new(None),
			game_id: Mutex::new(None),
			studio_mode: Mutex::new(String::from("edit")),
			team_create: AtomicBool::new(false),
			scripts_only,
			validate_luau,
			validation_errors,
			vfs,
		})
	}

	pub fn name(&self) -> String {
		self.project().name.clone()
	}

	pub fn host(&self) -> Option<String> {
		self.project().host.clone()
	}

	pub fn port(&self) -> Option<u16> {
		self.project().port
	}

	pub fn project(&self) -> MutexGuard<'_, Project> {
		lock!(self.project)
	}

	pub fn tree(&self) -> MutexGuard<'_, Tree> {
		lock!(self.tree)
	}

	pub fn vfs(&self) -> Arc<Vfs> {
		self.vfs.clone()
	}

	pub fn queue(&self) -> Arc<Queue> {
		self.queue.clone()
	}

	/// Prompt the Studio plugin is waiting on, if any
	pub fn consent(&self) -> Arc<Consent> {
		self.consent.clone()
	}

	/// Request/response RPC broker for exec, diff, pull, and sync-file
	pub fn rpc(&self) -> Arc<RpcBroker> {
		self.rpc.clone()
	}

	/// Remembers which place the editor is on, so `list` and `status` can tell
	/// two sessions apart without opening Studio
	pub fn note_place(&self, place_id: u64) {
		*lock!(self.place) = Some(place_id);
	}

	pub fn note_studio_info(
		&self,
		place_id: Option<u64>,
		game_id: Option<u64>,
		mode: Option<&str>,
		team_create: Option<bool>,
	) {
		if let Some(pid) = place_id {
			*lock!(self.place) = Some(pid);
		}
		if let Some(gid) = game_id {
			*lock!(self.game_id) = Some(gid);
		}
		if let Some(m) = mode {
			*lock!(self.studio_mode) = m.to_owned();
		}
		if let Some(tc) = team_create {
			self.team_create.store(tc, Ordering::Relaxed);
		}
	}

	pub fn place(&self) -> Option<u64> {
		*lock!(self.place)
	}

	pub fn game_id(&self) -> Option<u64> {
		*lock!(self.game_id)
	}

	pub fn studio_mode(&self) -> String {
		if self.queue.is_in_playtest() {
			String::from("play")
		} else {
			lock!(self.studio_mode).clone()
		}
	}

	/// Returns true when Studio is currently running a Playtest.
	pub fn is_in_play_mode(&self) -> bool {
		self.queue.is_in_playtest() || *lock!(self.studio_mode) == "play"
	}

	/// Number of disk changes queued while Studio is in Playtest.
	pub fn pending_playtest_changes(&self) -> usize {
		self.queue.pending_playtest_changes()
	}

	pub fn team_create(&self) -> bool {
		self.team_create.load(Ordering::Relaxed)
	}

	pub fn scripts_only(&self) -> bool {
		self.scripts_only.load(Ordering::Relaxed)
	}

	pub fn set_scripts_only(&self, enabled: bool) {
		self.scripts_only.store(enabled, Ordering::Relaxed);
	}

	pub fn validate_luau(&self) -> bool {
		self.validate_luau.load(Ordering::Relaxed)
	}

	pub fn set_validate_luau(&self, enabled: bool) {
		self.validate_luau.store(enabled, Ordering::Relaxed);
	}

	pub fn validation_errors(&self) -> Vec<SyntaxIssue> {
		lock!(self.validation_errors).clone()
	}

	pub fn set_validation_errors(&self, issues: Vec<SyntaxIssue>) {
		*lock!(self.validation_errors) = issues;
	}

	pub fn processor(&self) -> Arc<Processor> {
		self.processor.clone()
	}

	/// Validates every Luau script currently in the project tree.
	pub fn validate_project_luau(&self) -> Vec<SyntaxIssue> {
		let tree = self.tree();
		let mut issues = Vec::new();
		validate_tree_walk(&tree, tree.root_ref(), &mut issues);
		issues
	}

	/// Re-scans the project from disk against the in-memory Tree and computes
	/// the diff (used by `polaris push` one-shot).
	pub fn rescan_disk(
		&self,
		scripts_only_override: Option<bool>,
		validate: bool,
	) -> Result<(Changes, Vec<SyntaxIssue>)> {
		let mut tree = self.tree();
		let root_id = tree.root_ref();
		let mut changes = read::process_changes(root_id, &mut tree, &self.vfs).unwrap_or_else(Changes::new);

		let scripts_only = scripts_only_override.unwrap_or_else(|| self.scripts_only());
		if scripts_only {
			changes = filter_changes_scripts_only(changes, &tree);
		}

		let mut issues = Vec::new();
		if validate {
			collect_changes_luau_issues(&changes, &tree, &mut issues);
			*lock!(self.validation_errors) = issues.clone();
		}

		Ok((changes, issues))
	}

	/// Finds the instance Ref corresponding to a file path on disk.
	pub fn find_ref_for_path(&self, target: &Path) -> Option<Ref> {
		let tree = self.tree();
		let canonical_target = target.canonicalize().ok();

		if let Some(ids) = tree.get_ids(target) {
			if let Some(&id) = ids.first() {
				return Some(id);
			}
		}

		for (path, ids) in tree.id_map().iter_all() {
			if path == target {
				if let Some(&id) = ids.first() {
					return Some(id);
				}
			}
			if let (Some(ref c_target), Ok(c_path)) = (&canonical_target, path.canonicalize()) {
				if c_target == &c_path {
					if let Some(&id) = ids.first() {
						return Some(id);
					}
				}
			}
		}

		None
	}

	/// Collects every Luau script in the in-memory tree with its Ref, relative
	/// disk path, DataModel path, and normalized SHA-256 hash for live Studio verification.
	pub fn collect_script_hashes(&self) -> Vec<crate::server::VerifySyncEntry> {
		let workspace_dir = self.project().workspace_dir.clone();
		let tree = self.tree();
		let mut out = Vec::new();

		fn walk(
			tree: &Tree,
			id: Ref,
			prefix: &str,
			workspace_dir: &Path,
			out: &mut Vec<crate::server::VerifySyncEntry>,
		) {
			let Some(inst) = tree.get_instance(id) else {
				return;
			};

			let next_prefix = if id == tree.root_ref() {
				String::new()
			} else if prefix.is_empty() {
				inst.name.clone()
			} else {
				format!("{prefix}.{}", inst.name)
			};

			if util::is_script(&inst.class) {
				if let Some(Variant::String(source)) = inst.properties.get(&ustr("Source")) {
					let file = tree
						.get_meta(id)
						.and_then(|m| {
							m.source.paths().first().map(|p| {
								p.strip_prefix(workspace_dir)
									.unwrap_or(p)
									.to_string_lossy()
									.replace('\\', "/")
							})
						})
						.unwrap_or_else(|| next_prefix.clone());

					out.push(crate::server::VerifySyncEntry {
						id,
						file,
						path: next_prefix.clone(),
						disk_hash: hash::sha256_source(source),
					});
				}
			}

			for &child in inst.children() {
				walk(tree, child, &next_prefix, workspace_dir, out);
			}
		}

		walk(&tree, tree.root_ref(), "", &workspace_dir, &mut out);
		out
	}

	/// Collects all Luau script sources present in a `Changes` batch so Studio can
	/// pre-compile them with real `loadstring` before applying changes.
	pub fn collect_changes_scripts(&self, changes: &Changes) -> Vec<crate::server::CompileCheckScript> {
		let workspace_dir = self.project().workspace_dir.clone();
		let tree = self.tree();
		let mut out = Vec::new();

		let rel_file = |p: &Path| {
			p.strip_prefix(&workspace_dir)
				.unwrap_or(p)
				.to_string_lossy()
				.replace('\\', "/")
		};

		fn walk_snap(
			snap: &Snapshot,
			workspace_dir: &Path,
			out: &mut Vec<crate::server::CompileCheckScript>,
		) {
			if util::is_script(&snap.class) {
				if let Some(Variant::String(source)) = snap.properties.get(&ustr("Source")) {
					let file = snap
						.meta
						.source
						.paths()
						.first()
						.map(|p| {
							p.strip_prefix(workspace_dir)
								.unwrap_or(p)
								.to_string_lossy()
								.replace('\\', "/")
						})
						.unwrap_or_else(|| snap.name.clone());
					out.push(crate::server::CompileCheckScript {
						file,
						source: source.clone(),
					});
				}
			}
			for child in &snap.children {
				walk_snap(child, workspace_dir, out);
			}
		}

		for added in &changes.additions {
			if util::is_script(&added.class) {
				if let Some(Variant::String(source)) = added.properties.get(&ustr("Source")) {
					let file = added
						.meta
						.source
						.paths()
						.first()
						.map(|p| rel_file(p))
						.unwrap_or_else(|| added.name.clone());
					out.push(crate::server::CompileCheckScript {
						file,
						source: source.clone(),
					});
				}
			}
			for child in &added.children {
				walk_snap(child, &workspace_dir, &mut out);
			}
		}

		for updated in &changes.updates {
			if let Some(properties) = &updated.properties {
				let is_script = updated
					.class
					.as_ref()
					.map(|c| util::is_script(c))
					.or_else(|| tree.get_instance(updated.id).map(|i| util::is_script(&i.class)))
					.unwrap_or(false);
				if is_script {
					if let Some(Variant::String(source)) = properties.get(&ustr("Source")) {
						let file = tree
							.get_meta(updated.id)
							.and_then(|m| m.source.paths().first().map(|p| rel_file(p)))
							.or_else(|| tree.get_instance(updated.id).map(|i| i.name.clone()))
							.unwrap_or_else(|| String::from("<script>"));
						out.push(crate::server::CompileCheckScript {
							file,
							source: source.clone(),
						});
					}
				}
			}
		}

		out
	}

	/// Builds `UpdatedSnapshot`s from disk/tree for a set of drifted script Refs
	/// so `polaris_push` can reconcile Studio scripts whose SHA-256 mismatched disk.
	pub fn build_script_reconcile_changes(&self, ids: &[Ref]) -> Changes {
		let tree = self.tree();
		let mut changes = Changes::new();

		for &id in ids {
			let Some(inst) = tree.get_instance(id) else {
				continue;
			};
			if !util::is_script(&inst.class) {
				continue;
			}
			if let Some(source) = inst.properties.get(&ustr("Source")) {
				let mut props = rbx_dom_weak::UstrMap::default();
				props.insert(ustr("Source"), source.clone());
				changes.update(crate::core::snapshot::UpdatedSnapshot {
					id,
					name: None,
					class: None,
					properties: Some(props),
					meta: None,
				});
			}
		}

		changes
	}

	/// Create snapshot of the tree or a subtree
	pub fn snapshot(&self, instance: Ref) -> Option<AddedSnapshot> {
		let tree = self.tree();
		let scripts_only = self.scripts_only();

		fn walk(children: &[Ref], tree: &Tree, scripts_only: bool) -> Vec<Snapshot> {
			let mut snapshot_children = Vec::new();

			for child_id in children {
				let meta = tree.get_meta(*child_id).unwrap();
				let child = tree.get_instance(*child_id).unwrap();

				let nested = walk(child.children(), tree, scripts_only);

				if scripts_only
					&& !util::is_script(&child.class)
					&& !util::is_service(&child.class)
					&& nested.is_empty()
				{
					continue;
				}

				let mut meta = meta.clone();
				if scripts_only {
					meta.keep_unknowns = true;
				}

				let snapshot = Snapshot::new()
					.with_id(child.referent())
					.with_name(&child.name)
					.with_class(&child.class)
					.with_properties(child.properties.clone())
					.with_children(nested)
					.with_meta(meta);

				snapshot_children.push(snapshot);
			}

			snapshot_children
		}

		let root = if instance.is_some() {
			tree.get_instance(instance)?
		} else {
			tree.root()
		};
		let mut meta = tree.get_meta(root.referent()).unwrap().clone();
		if scripts_only {
			meta.keep_unknowns = true;
		}

		Some(
			Snapshot::new()
				.with_id(root.referent())
				.with_name(&root.name)
				.with_class(&root.class)
				.with_properties(root.properties.clone())
				.with_children(walk(root.children(), &tree, scripts_only))
				.with_meta(meta)
				.as_new(root.parent()),
		)
	}

	/// Build the tree into a file, either XML or binary
	pub fn build(&self, path: &Path, xml: bool) -> Result<()> {
		let writer = BufWriter::new(File::create(path)?);
		let tree = lock!(&self.tree);

		let root_refs = if self.project().is_place() {
			tree.place_root_refs().to_vec()
		} else {
			vec![tree.root_ref()]
		};

		if xml {
			rbx_xml::to_writer_default(writer, tree.inner(), &root_refs)?;
		} else {
			rbx_binary::to_writer(writer, tree.inner(), &root_refs)?;
		}

		Ok(())
	}

	/// Write sourcemap of the tree
	pub fn sourcemap(&self, path: Option<PathBuf>, non_scripts: bool) -> Result<()> {
		let tree = lock!(&self.tree);
		let dom = tree.inner();

		let workspace_dir = &self.project().workspace_dir;

		fn walk(tree: &Tree, id: Ref, workspace_dir: &Path, non_scripts: bool) -> Option<SourcemapNode> {
			let instance = tree.get_instance(id).unwrap();

			let children: Vec<SourcemapNode> = instance
				.children()
				.iter()
				.filter_map(|&child_id| walk(tree, child_id, workspace_dir, non_scripts))
				.collect();

			if children.is_empty() && (!non_scripts && !util::is_script(&instance.class)) {
				return None;
			}

			let file_paths = tree.get_meta(id).map_or(Vec::new(), |meta| {
				meta.source
					.relevant()
					.iter()
					.filter_map(|entry| match entry {
						SourceEntry::File(path) | SourceEntry::Data(path) | SourceEntry::Project(path) => {
							Some(path.strip_prefix(workspace_dir).unwrap_or(path).to_owned())
						}
						_ => None,
					})
					.collect()
			});

			Some(SourcemapNode {
				name: instance.name.clone(),
				class_name: instance.class,
				file_paths,
				children,
			})
		}

		let sourcemap = walk(&tree, dom.root_ref(), workspace_dir, non_scripts);

		if let Some(path) = path {
			let writer = BufWriter::new(File::create(path)?);
			serde_json::to_writer(writer, &sourcemap)?;
		} else {
			println!("{}", serde_json::to_string(&sourcemap)?);
		}

		Ok(())
	}

	pub fn open(&self, instance: Ref) -> Result<()> {
		let tree = self.tree();

		let mut sources = if let Some(meta) = tree.get_meta(instance) {
			meta.source.relevant().to_owned()
		} else {
			Vec::new()
		};

		sources.sort_by_key(|source| source.index());

		if let Some(source) = sources.first() {
			open::that(source.path())?;
			Ok(())
		} else {
			bail!("No matching file was found")
		}
	}
}

fn validate_tree_walk(tree: &Tree, id: Ref, issues: &mut Vec<SyntaxIssue>) {
	let Some(instance) = tree.get_instance(id) else {
		return;
	};

	if util::is_script(&instance.class) {
		if let Some(Variant::String(source)) = instance.properties.get(&ustr("Source")) {
			let file = tree
				.get_meta(id)
				.and_then(|m| m.source.paths().first().map(|p| p.to_string_lossy().to_string()));
			issues.extend(luau_check::validate_luau(source, file.as_deref()));
		}
	}

	for &child in instance.children() {
		validate_tree_walk(tree, child, issues);
	}
}

fn snapshot_contains_script(snapshot: &Snapshot) -> bool {
	if util::is_script(&snapshot.class) {
		return true;
	}
	snapshot.children.iter().any(snapshot_contains_script)
}

pub fn filter_changes_scripts_only(changes: Changes, tree: &Tree) -> Changes {
	let mut filtered = Changes::new();

	for added in changes.additions {
		if util::is_script(&added.class) || added.children.iter().any(snapshot_contains_script) {
			filtered.additions.push(added);
		}
	}

	for updated in changes.updates {
		let is_script = updated
			.class
			.as_ref()
			.map(|c| util::is_script(c))
			.or_else(|| tree.get_instance(updated.id).map(|i| util::is_script(&i.class)))
			.unwrap_or(false);
		if is_script {
			filtered.updates.push(updated);
		}
	}

	for removed in changes.removals {
		let is_script = tree
			.get_instance(removed)
			.map(|i| util::is_script(&i.class))
			.unwrap_or(true);
		if is_script {
			filtered.removals.push(removed);
		}
	}

	filtered
}

pub fn collect_changes_luau_issues(changes: &Changes, tree: &Tree, issues: &mut Vec<SyntaxIssue>) {
	fn walk_snapshot(snapshot: &Snapshot, issues: &mut Vec<SyntaxIssue>) {
		if util::is_script(&snapshot.class) {
			if let Some(Variant::String(source)) = snapshot.properties.get(&ustr("Source")) {
				let file = snapshot
					.meta
					.source
					.paths()
					.first()
					.map(|p| p.to_string_lossy().to_string());
				issues.extend(luau_check::validate_luau(source, file.as_deref()));
			}
		}
		for child in &snapshot.children {
			walk_snapshot(child, issues);
		}
	}

	for added in &changes.additions {
		if util::is_script(&added.class) {
			if let Some(Variant::String(source)) = added.properties.get(&ustr("Source")) {
				let file = added
					.meta
					.source
					.paths()
					.first()
					.map(|p| p.to_string_lossy().to_string());
				issues.extend(luau_check::validate_luau(source, file.as_deref()));
			}
		}
		for child in &added.children {
			walk_snapshot(child, issues);
		}
	}

	for updated in &changes.updates {
		if let Some(properties) = &updated.properties {
			let is_script = updated
				.class
				.as_ref()
				.map(|c| util::is_script(c))
				.or_else(|| tree.get_instance(updated.id).map(|i| util::is_script(&i.class)))
				.unwrap_or(false);
			if is_script {
				if let Some(Variant::String(source)) = properties.get(&ustr("Source")) {
					let file = tree
						.get_meta(updated.id)
						.and_then(|m| m.source.paths().first().map(|p| p.to_string_lossy().to_string()));
					issues.extend(luau_check::validate_luau(source, file.as_deref()));
				}
			}
		}
	}
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SourcemapNode {
	name: String,
	class_name: Ustr,
	#[serde(skip_serializing_if = "Vec::is_empty")]
	file_paths: Vec<PathBuf>,
	#[serde(skip_serializing_if = "Vec::is_empty")]
	children: Vec<SourcemapNode>,
}
