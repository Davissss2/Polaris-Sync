use anyhow::{anyhow, Result};
use colored::Colorize;
use crossbeam_channel::{bounded, select, Sender};
use log::{debug, error, info, trace, warn};
use rbx_dom_weak::{
	types::{Ref, Variant},
	ustr,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
	collections::HashMap,
	io::IsTerminal,
	path::Path,
	sync::{
		atomic::{AtomicBool, Ordering},
		Arc, Mutex,
	},
	thread::Builder,
	time::Duration,
};

use super::{
	baseline::{self, DriftedScript},
	changes::Changes,
	collect_changes_luau_issues,
	consent::Consent,
	filter_changes_scripts_only, hash,
	queue::Queue,
	rpc::RpcBroker,
	snapshot::Snapshot,
	tree::Tree,
};
use crate::{
	argon_error, argon_warn,
	config::Config,
	constants::is_blacklisted_path,
	lock, logger,
	luau_check::SyntaxIssue,
	project::{Project, ProjectDetails},
	server::{self, VerifySyncEntry, VerifySyncRequest},
	util,
	vfs::{Vfs, VfsEvent},
};

pub mod read;
pub mod write;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WriteRequest {
	pub changes: Changes,
	pub client_id: u32,
	#[serde(default)]
	pub force: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WriteReport {
	pub accepted: bool,
	pub files_written: usize,
	pub written_paths: Vec<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub rejected_reason: Option<String>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub errors: Vec<String>,
}

impl WriteReport {
	pub fn merge(&mut self, other: WriteReport) {
		if other.accepted {
			self.accepted = true;
		}
		if self.rejected_reason.is_none() && other.rejected_reason.is_some() {
			self.rejected_reason = other.rejected_reason;
		}
		for p in other.written_paths {
			if !self.written_paths.contains(&p) {
				self.written_paths.push(p);
			}
		}
		self.files_written = self.written_paths.len();
		self.errors.extend(other.errors);
	}
}

struct WriteJob {
	request: WriteRequest,
	force: bool,
	reply: Option<Sender<WriteReport>>,
}

pub struct Processor {
	writer: Sender<WriteJob>,
}

impl Processor {
	#[allow(clippy::too_many_arguments)]
	pub fn new(
		queue: Arc<Queue>,
		tree: Arc<Mutex<Tree>>,
		vfs: Arc<Vfs>,
		project: Arc<Mutex<Project>>,
		consent: Arc<Consent>,
		rpc: Arc<RpcBroker>,
		scripts_only: Arc<AtomicBool>,
		validate_luau: Arc<AtomicBool>,
		validation_errors: Arc<Mutex<Vec<SyntaxIssue>>>,
		place: Arc<Mutex<Option<u64>>>,
		game_id: Arc<Mutex<Option<u64>>>,
		initial_sync_mode: Arc<Mutex<String>>,
		baseline_lock: Arc<Mutex<()>>,
		watcher_drift_blocks: Arc<Mutex<Vec<DriftedScript>>>,
	) -> Self {
		let handler = Arc::new(Handler {
			queue,
			tree,
			vfs: vfs.clone(),
			project,
			consent,
			rpc,
			scripts_only,
			validate_luau,
			validation_errors,
			place,
			game_id,
			initial_sync_mode,
			baseline_lock,
			watcher_drift_blocks,
		});

		let handler = handler.clone();
		let (sender, receiver) = crossbeam_channel::unbounded::<WriteJob>();

		Builder::new()
			.name("processor".into())
			.spawn(move || -> Result<()> {
				let vfs_receiver = vfs.receiver();
				let client_receiver = receiver;

				loop {
					select! {
						recv(vfs_receiver) -> event => {
							handler.on_vfs_event(event?);
						}
						recv(client_receiver) -> job => {
							let job = job?;
							vfs.pause();
							let report = handler.on_client_event(job.request, job.force);
							vfs.resume();
							if let Some(reply) = job.reply {
								let _ = reply.send(report);
							}
						}
					}
				}
			})
			.unwrap();

		Self { writer: sender }
	}

	pub fn write(&self, request: WriteRequest) {
		let force = request.force;
		self.writer
			.send(WriteJob {
				request,
				force,
				reply: None,
			})
			.unwrap();
	}

	/// Applies client syncback changes synchronously on the processor thread and
	/// returns a verified `WriteReport` with actual files written and any errors.
	pub fn write_sync(&self, request: WriteRequest, force: bool) -> Result<WriteReport> {
		let (tx, rx) = bounded(1);
		let effective_force = force || request.force;
		self.writer
			.send(WriteJob {
				request,
				force: effective_force,
				reply: Some(tx),
			})
			.map_err(|err| anyhow!("Processor thread unavailable: {err}"))?;
		rx.recv()
			.map_err(|err| anyhow!("Processor dropped write reply before completing: {err}"))
	}
}

struct Handler {
	queue: Arc<Queue>,
	tree: Arc<Mutex<Tree>>,
	vfs: Arc<Vfs>,
	project: Arc<Mutex<Project>>,
	consent: Arc<Consent>,
	rpc: Arc<RpcBroker>,
	scripts_only: Arc<AtomicBool>,
	validate_luau: Arc<AtomicBool>,
	validation_errors: Arc<Mutex<Vec<SyntaxIssue>>>,
	place: Arc<Mutex<Option<u64>>>,
	game_id: Arc<Mutex<Option<u64>>>,
	initial_sync_mode: Arc<Mutex<String>>,
	baseline_lock: Arc<Mutex<()>>,
	watcher_drift_blocks: Arc<Mutex<Vec<DriftedScript>>>,
}

fn instance_full_path(tree: &Tree, id: Ref) -> String {
	let mut segments = Vec::new();
	let mut cur = id;
	let root = tree.root_ref();
	while cur != root && cur.is_some() {
		let Some(inst) = tree.get_instance(cur) else {
			break;
		};
		segments.push(inst.name.clone());
		cur = inst.parent();
	}
	segments.reverse();
	segments.join(".")
}

fn collect_subtree_scripts(
	tree: &Tree,
	id: Ref,
	workspace_dir: &Path,
	out: &mut HashMap<Ref, (String, String)>,
) {
	let Some(inst) = tree.get_instance(id) else {
		return;
	};
	if util::is_script(&inst.class) {
		let inst_path = instance_full_path(tree, id);
		let file = tree
			.get_meta(id)
			.and_then(|m| {
				m.source.paths().first().map(|p| {
					baseline::normalize_script_path(&p.strip_prefix(workspace_dir).unwrap_or(p).to_string_lossy())
				})
			})
			.unwrap_or_else(|| inst_path.clone());
		out.insert(id, (file, inst_path));
	}
	for &child in inst.children() {
		collect_subtree_scripts(tree, child, workspace_dir, out);
	}
}

fn collect_touched_scripts(
	changes: &Changes,
	tree: &Tree,
	workspace_dir: &Path,
	pre_scripts: &HashMap<Ref, (String, String)>,
) -> Vec<(VerifySyncEntry, bool)> {
	let mut out: Vec<(VerifySyncEntry, bool)> = Vec::new();
	let mut seen = std::collections::HashSet::new();

	fn walk_added_snap(
		snap: &Snapshot,
		parent_path: &str,
		workspace_dir: &Path,
		seen: &mut std::collections::HashSet<Ref>,
		out: &mut Vec<(VerifySyncEntry, bool)>,
	) {
		let inst_path = if parent_path.is_empty() {
			snap.name.clone()
		} else {
			format!("{parent_path}.{}", snap.name)
		};
		if util::is_script(&snap.class) && seen.insert(snap.id) {
			if let Some(Variant::String(source)) = snap.properties.get(&ustr("Source")) {
				let file = snap
					.meta
					.source
					.paths()
					.first()
					.map(|p| {
						baseline::normalize_script_path(&p.strip_prefix(workspace_dir).unwrap_or(p).to_string_lossy())
					})
					.unwrap_or_else(|| inst_path.clone());
				out.push((
					VerifySyncEntry {
						id: snap.id,
						file,
						path: inst_path.clone(),
						disk_hash: hash::sha256_source(source),
					},
					false,
				));
			}
		}
		for child in &snap.children {
			walk_added_snap(child, &inst_path, workspace_dir, seen, out);
		}
	}

	for added in &changes.additions {
		let parent_path = instance_full_path(tree, added.parent);
		let inst_path = if parent_path.is_empty() {
			added.name.clone()
		} else {
			format!("{parent_path}.{}", added.name)
		};
		if util::is_script(&added.class) && seen.insert(added.id) {
			if let Some(Variant::String(source)) = added.properties.get(&ustr("Source")) {
				let file = added
					.meta
					.source
					.paths()
					.first()
					.map(|p| {
						baseline::normalize_script_path(&p.strip_prefix(workspace_dir).unwrap_or(p).to_string_lossy())
					})
					.unwrap_or_else(|| inst_path.clone());
				out.push((
					VerifySyncEntry {
						id: added.id,
						file,
						path: inst_path.clone(),
						disk_hash: hash::sha256_source(source),
					},
					false,
				));
			}
		}
		for child in &added.children {
			walk_added_snap(child, &inst_path, workspace_dir, &mut seen, &mut out);
		}
	}

	for updated in &changes.updates {
		if !seen.insert(updated.id) {
			continue;
		}
		let Some(inst) = tree.get_instance(updated.id) else {
			continue;
		};
		if !util::is_script(&inst.class) {
			continue;
		}
		let source = updated
			.properties
			.as_ref()
			.and_then(|p| p.get(&ustr("Source")))
			.or_else(|| inst.properties.get(&ustr("Source")));
		if let Some(Variant::String(source)) = source {
			let inst_path = instance_full_path(tree, updated.id);
			let file = tree
				.get_meta(updated.id)
				.and_then(|m| {
					m.source.paths().first().map(|p| {
						baseline::normalize_script_path(&p.strip_prefix(workspace_dir).unwrap_or(p).to_string_lossy())
					})
				})
				.unwrap_or_else(|| inst_path.clone());
			out.push((
				VerifySyncEntry {
					id: updated.id,
					file,
					path: inst_path,
					disk_hash: hash::sha256_source(source),
				},
				false,
			));
		}
	}

	for &removed_id in &changes.removals {
		if !seen.insert(removed_id) {
			continue;
		}
		if let Some((file, inst_path)) = pre_scripts.get(&removed_id) {
			out.push((
				VerifySyncEntry {
					id: removed_id,
					file: file.clone(),
					path: inst_path.clone(),
					// Empty sentinel guarantees VerifySyncRequest reports Studio's live hash if still present
					disk_hash: String::new(),
				},
				true,
			));
		}
	}

	out
}

impl Handler {
	#[profiling::function]
	fn on_vfs_event(&self, event: VfsEvent) {
		profiling::start_frame!();

		trace!("Received VFS event: {event:?}");

		let path = event.path();
		if is_blacklisted_path(path) {
			trace!("Processing of {path:?} aborted: blacklisted");
			return;
		}

		let workspace_dir = lock!(self.project).workspace_dir.clone();

		let (changes, touched_scripts) = {
			let mut tree = lock!(self.tree);

			let ids = {
				let mut current_path = path;

				loop {
					if let Some(ids) = tree.get_ids(current_path) {
						break ids.to_owned();
					}

					match current_path.parent() {
						Some(parent) => current_path = parent,
						None => {
							trace!("No ID found for path {path:?}");
							return;
						}
					}
				}
			};

			let mut pre_scripts = HashMap::new();
			for &id in &ids {
				collect_subtree_scripts(&tree, id, &workspace_dir, &mut pre_scripts);
			}

			let mut changes = Changes::new();

			for id in ids {
				if let Some(processed) = read::process_changes(id, &mut tree, &self.vfs) {
					changes.extend(processed);
				}
			}

			if self.scripts_only.load(Ordering::Relaxed) {
				changes = filter_changes_scripts_only(changes, &tree);
			}

			if !changes.is_empty() && self.validate_luau.load(Ordering::Relaxed) {
				let mut issues = Vec::new();
				collect_changes_luau_issues(&changes, &tree, &mut issues);

				if !issues.is_empty() {
					for issue in &issues {
						let file = issue.file.as_deref().unwrap_or("<script>");
						argon_error!(
							"Luau syntax error in {}:{}:{}: {} (push blocked)",
							file,
							issue.line,
							issue.column,
							issue.message
						);
					}
					*lock!(self.validation_errors) = issues;
					return;
				} else {
					lock!(self.validation_errors).clear();
				}
			}

			let touched_scripts = if !changes.is_empty() {
				collect_touched_scripts(&changes, &tree, &workspace_dir, &pre_scripts)
			} else {
				Vec::new()
			};

			(changes, touched_scripts)
		};

		if !changes.is_empty() {
			// Hard anti-cross-push guard: never auto-sync disk edits to an unbound published Studio place
			{
				let place = *lock!(self.place);
				let game = *lock!(self.game_id);
				if let Err((code, reason)) = lock!(self.project).check_strict_place_binding(place, game) {
					argon_warn!("[{code}] Auto-sync blocked: {reason}");
					return;
				}
			}

			// Remote Studio drift guard for file-watcher edits:
			// Verify `Studio SHA == baseline SHA` before overwriting any script in Studio.
			let has_edit_client = self.queue.has_client_with_role("edit");
			if !touched_scripts.is_empty() && has_edit_client {
				if self.queue.is_in_playtest() {
					argon_warn!(
						"[IN_PLAY_MODE] Watcher auto-sync skipped while Studio is in Playtest; run `polaris push` after stopping Playtest."
					);
					return;
				}

				let verify_entries: Vec<VerifySyncEntry> =
					touched_scripts.iter().map(|(entry, _)| entry.clone()).collect();
				let (req_id, rx) = self.rpc.register();
				if let Err(err) = self.queue.push_to_role(
					VerifySyncRequest {
						request_id: req_id.clone(),
						scripts: verify_entries,
						validate: false,
					},
					"edit",
				) {
					self.rpc.cancel(&req_id);
					argon_warn!("[REMOTE_STUDIO_DRIFT] Watcher auto-sync blocked: failed to verify Studio SHA ({err})");
					return;
				}

				let reply = match self.rpc.wait_json(&req_id, rx, Duration::from_secs(5)) {
					Ok(val) => val,
					Err(err) => {
						argon_warn!(
							"[REMOTE_STUDIO_DRIFT] Watcher auto-sync blocked: Studio did not confirm SHA within timeout ({err}). Run `polaris diff` or `polaris pull`."
						);
						return;
					}
				};

				let mismatched = reply
					.get("mismatched")
					.and_then(Value::as_array)
					.cloned()
					.unwrap_or_default();

				let baseline_opt = {
					let _guard = lock!(self.baseline_lock);
					baseline::load(&workspace_dir)
				};

				let mut drifted = Vec::new();
				for (entry, is_removal) in &touched_scripts {
					let found_mismatch = mismatched.iter().find(|m| {
						let m_path = m.get("path").and_then(Value::as_str).unwrap_or("");
						let m_file = m.get("file").and_then(Value::as_str).unwrap_or("");
						baseline::normalize_instance_path(m_path) == baseline::normalize_instance_path(&entry.path)
							|| baseline::normalize_script_path(m_file) == baseline::normalize_script_path(&entry.file)
					});

					let base_sha = baseline_opt
						.as_ref()
						.and_then(|b| b.get_sha_by_file_or_instance(Some(&entry.file), &entry.path));

					if *is_removal {
						match found_mismatch {
							Some(m) if m.get("reason").and_then(Value::as_str) == Some("missing_in_studio") => {}
							Some(m) if m.get("reason").and_then(Value::as_str) == Some("hash_mismatch") => {
								if let Some(studio) = m.get("studioHash").and_then(Value::as_str) {
									if let Some(d) = baseline::check_script_drift(
										&entry.file,
										&entry.path,
										None,
										Some(studio),
										base_sha,
									) {
										drifted.push(d);
									}
								} else {
									drifted.push(DriftedScript {
										file: baseline::normalize_script_path(&entry.file),
										instance_path: baseline::normalize_instance_path(&entry.path),
										reason: String::from("studio_unverifiable:hash_mismatch"),
										studio_sha: None,
										disk_sha: None,
										baseline_sha: base_sha.map(str::to_owned),
									});
								}
							}
							Some(m) => {
								let r = m.get("reason").and_then(Value::as_str).unwrap_or("unknown");
								drifted.push(DriftedScript {
									file: baseline::normalize_script_path(&entry.file),
									instance_path: baseline::normalize_instance_path(&entry.path),
									reason: format!("studio_unverifiable:{r}"),
									studio_sha: m.get("studioHash").and_then(Value::as_str).map(str::to_owned),
									disk_sha: None,
									baseline_sha: base_sha.map(str::to_owned),
								});
							}
							None => {
								drifted.push(DriftedScript {
									file: baseline::normalize_script_path(&entry.file),
									instance_path: baseline::normalize_instance_path(&entry.path),
									reason: String::from("studio_unverifiable:missing_reply"),
									studio_sha: None,
									disk_sha: None,
									baseline_sha: base_sha.map(str::to_owned),
								});
							}
						}
					} else {
						let studio_sha: Option<&str> = match found_mismatch {
							None => Some(entry.disk_hash.as_str()),
							Some(m) => match m.get("reason").and_then(Value::as_str) {
								Some("duplicate_sibling") => Some(entry.disk_hash.as_str()),
								Some("missing_in_studio") => None,
								Some("hash_mismatch") => {
									if let Some(sh) = m.get("studioHash").and_then(Value::as_str) {
										Some(sh)
									} else {
										drifted.push(DriftedScript {
											file: baseline::normalize_script_path(&entry.file),
											instance_path: baseline::normalize_instance_path(&entry.path),
											reason: String::from("studio_unverifiable:hash_mismatch"),
											studio_sha: None,
											disk_sha: Some(entry.disk_hash.clone()),
											baseline_sha: base_sha.map(str::to_owned),
										});
										continue;
									}
								}
								other => {
									drifted.push(DriftedScript {
										file: baseline::normalize_script_path(&entry.file),
										instance_path: baseline::normalize_instance_path(&entry.path),
										reason: format!("studio_unverifiable:{}", other.unwrap_or("unknown")),
										studio_sha: m.get("studioHash").and_then(Value::as_str).map(str::to_owned),
										disk_sha: Some(entry.disk_hash.clone()),
										baseline_sha: base_sha.map(str::to_owned),
									});
									continue;
								}
							},
						};

						if let Some(d) = baseline::check_script_drift(
							&entry.file,
							&entry.path,
							Some(&entry.disk_hash),
							studio_sha,
							base_sha,
						) {
							drifted.push(d);
						}
					}
				}

				if !drifted.is_empty() {
					for d in &drifted {
						argon_warn!(
							"[REMOTE_STUDIO_DRIFT] Watcher blocked overwrite of {} ({}): Studio SHA ({}) != baseline SHA ({}). Run `polaris pull` or `polaris push --force-overwrite`.",
							d.file,
							d.reason,
							d.studio_sha.as_deref().unwrap_or("none"),
							d.baseline_sha.as_deref().unwrap_or("none"),
						);
					}
					*lock!(self.watcher_drift_blocks) = drifted;
					return;
				}
			}

			trace!("Synced {} changes", changes.total());

			let result = self.queue.push(server::SyncChanges(changes), None);

			match result {
				Ok(()) => {
					trace!("Added changes to the queue");
					if !touched_scripts.is_empty() && has_edit_client {
						let place_id = *lock!(self.place);
						let _guard = lock!(self.baseline_lock);
						let mut b = baseline::load(&workspace_dir)
							.unwrap_or_else(|| baseline::SyncBaseline::new("watcher", place_id));
						b.touch("watcher", place_id);
						for (entry, is_removal) in &touched_scripts {
							if *is_removal {
								b.remove_file(&entry.file);
							} else {
								b.upsert(&entry.file, Some(&entry.path), &entry.disk_hash);
							}
						}
						if let Err(err) = baseline::save(&workspace_dir, &b) {
							warn!("Failed to update sync baseline after watcher push: {err}");
						}
						lock!(self.watcher_drift_blocks).clear();
					}
				}
				Err(err) => {
					error!("Failed to add changes to the queue: {err}");
				}
			}
		} else {
			trace!("No changes detected when processing path: {path:?}");
		}

		let mut project = lock!(self.project);

		if project.path == path {
			if let VfsEvent::Write(_) = event {
				debug!("Project file was modified. Reloading project..");

				let tree = lock!(self.tree);
				let scripts_only = self.scripts_only.load(Ordering::Relaxed);
				let initial_mode = lock!(self.initial_sync_mode).clone();
				let has_baseline = {
					let _guard = lock!(self.baseline_lock);
					baseline::exists(&project.workspace_dir)
				};
				let old_details = ProjectDetails::from_project(&project, &tree)
					.with_scripts_only(scripts_only)
					.with_initial_sync(initial_mode.clone(), has_baseline);

				match project.reload() {
					Ok(project) => {
						info!("Project reloaded");

						let details = ProjectDetails::from_project(project, &tree)
							.with_scripts_only(scripts_only)
							.with_initial_sync(initial_mode, has_baseline);

						if details == old_details {
							return;
						}

						match self.queue.push(server::SyncDetails(details), None) {
							Ok(()) => trace!("Project details synced"),
							Err(err) => warn!("Failed to sync project details: {err}"),
						}
					}
					Err(err) => error!("Failed to reload project: {err}"),
				}
			} else if let VfsEvent::Delete(_) = event {
				argon_error!("Warning! Top level project file was deleted. This might cause unexpected behavior. Skipping processing of changes!");
			}
		}
	}

	#[profiling::function]
	fn on_client_event(&self, request: WriteRequest, force: bool) -> WriteReport {
		profiling::start_frame!();

		let mut changes = request.changes;
		let client_id = request.client_id;

		if self.scripts_only.load(Ordering::Relaxed) {
			let tree = lock!(self.tree);
			changes = filter_changes_scripts_only(changes, &tree);
		}

		if changes.is_empty() {
			return WriteReport {
				accepted: true,
				..WriteReport::default()
			};
		}

		trace!("Received client event: {:?} changes", changes.total());

		let threshold = Config::new().changes_threshold;
		if changes.total() > threshold {
			let auto_accept = force || self.consent.is_auto_accept() || util::env_yes();
			let accept = if auto_accept {
				true
			} else if std::io::stdin().is_terminal() {
				logger::prompt(
					&format!(
						"You are about to apply {}, {} and {}. Do you want to continue?",
						format!("{} additions", changes.additions.len()).bold().green(),
						format!("{} updates", changes.updates.len()).bold().blue(),
						format!("{} removals", changes.removals.len()).bold().red(),
					),
					true,
				)
			} else {
				argon_warn!(
					"Rejected {} changes from the client: above changes_threshold ({}) and no terminal to confirm",
					changes.total().to_string().bold(),
					threshold
				);

				false
			};

			if !accept {
				trace!(
					"Aborted applying client event! {} changes were not applied",
					changes.total()
				);

				match self.queue.disconnect("Client and server got out of sync!", client_id) {
					Ok(()) => trace!("Client {client_id} disconnected"),
					Err(err) => warn!("Failed to disconnect client: {err}"),
				}

				return WriteReport {
					accepted: false,
					files_written: 0,
					written_paths: Vec::new(),
					rejected_reason: Some(format!(
						"Rejected {} changes from Studio: exceeds changes_threshold ({threshold}) without an interactive terminal or `-y` / explicit pull",
						changes.total()
					)),
					errors: Vec::new(),
				};
			}
		}

		let workspace_dir = lock!(self.project).workspace_dir.clone();
		let mut tree = lock!(self.tree);
		let mut tracker = write::WriteTracker::default();
		let mut errors = Vec::new();

		for snapshot in changes.additions {
			let name = snapshot.name.clone();
			if let Err(err) = write::apply_addition_tracked(snapshot, &mut tree, &self.vfs, &mut tracker) {
				let msg = format!("Failed to apply addition '{name}': {err}");
				error!("{msg}");
				errors.push(msg);
			}
		}

		for snapshot in changes.updates {
			let id = snapshot.id;
			if let Err(err) = write::apply_update_tracked(snapshot, &mut tree, &self.vfs, &mut tracker) {
				let msg = format!("Failed to apply update {id:?}: {err}");
				error!("{msg}");
				errors.push(msg);
			}
		}

		for id in changes.removals {
			if let Err(err) = write::apply_removal(id, &mut tree, &self.vfs) {
				let msg = format!("Failed to apply removal {id:?}: {err}");
				error!("{msg}");
				errors.push(msg);
			}
		}

		if errors.is_empty() {
			trace!("Changes applied successfully");
		}

		// Verify written paths actually exist on disk/VFS and collect baseline upserts
		let mut verified_paths = Vec::new();
		let mut baseline_upserts: Vec<(String, Option<String>, String)> = Vec::new();
		for path in &tracker.written_paths {
			if self.vfs.is_file(path) {
				let display = baseline::normalize_script_path(
					&path.strip_prefix(&workspace_dir).unwrap_or(path).to_string_lossy(),
				);
				if let Some(ids) = tree.get_ids(path).or_else(|| tree.get_ids_normalized(path)) {
					if let Some(&id) = ids.first() {
						if let Some(inst) = tree.get_instance(id) {
							if util::is_script(&inst.class) {
								if let Some(Variant::String(source)) = inst.properties.get(&ustr("Source")) {
									let inst_path = instance_full_path(&tree, id);
									baseline_upserts.push((
										display.clone(),
										Some(inst_path),
										hash::sha256_source(source),
									));
								}
							}
						}
					}
				}
				verified_paths.push(display);
			} else {
				errors.push(format!("Post-write check failed: file missing on disk: {}", path.display()));
			}
		}

		drop(tree);

		if !baseline_upserts.is_empty() {
			let place_id = *lock!(self.place);
			let _guard = lock!(self.baseline_lock);
			let mut b = baseline::load(&workspace_dir)
				.unwrap_or_else(|| baseline::SyncBaseline::new("syncback", place_id));
			b.touch("syncback", place_id);
			for (file, inst_path, sha) in &baseline_upserts {
				b.upsert(file, inst_path.as_deref(), sha);
			}
			if let Err(err) = baseline::save(&workspace_dir, &b) {
				warn!("Failed to update sync baseline after Studio write: {err}");
			}
		}

		for skipped in tracker.skipped {
			errors.push(skipped);
		}

		self.queue.push(server::SyncbackChanges(), Some(0)).ok();

		WriteReport {
			accepted: true,
			files_written: verified_paths.len(),
			written_paths: verified_paths,
			rejected_reason: None,
			errors,
		}
	}
}
