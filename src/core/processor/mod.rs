use anyhow::{anyhow, Result};
use colored::Colorize;
use crossbeam_channel::{bounded, select, Sender};
use log::{debug, error, info, trace, warn};
use serde::{Deserialize, Serialize};
use std::{
	io::IsTerminal,
	sync::{
		atomic::{AtomicBool, Ordering},
		Arc, Mutex,
	},
	thread::Builder,
};

use super::{
	changes::Changes, collect_changes_luau_issues, consent::Consent, filter_changes_scripts_only, queue::Queue,
	tree::Tree,
};
use crate::{
	argon_error, argon_warn,
	config::Config,
	constants::BLACKLISTED_PATHS,
	lock, logger,
	luau_check::SyntaxIssue,
	project::{Project, ProjectDetails},
	server, util,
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
		scripts_only: Arc<AtomicBool>,
		validate_luau: Arc<AtomicBool>,
		validation_errors: Arc<Mutex<Vec<SyntaxIssue>>>,
		place: Arc<Mutex<Option<u64>>>,
		game_id: Arc<Mutex<Option<u64>>>,
	) -> Self {
		let handler = Arc::new(Handler {
			queue,
			tree,
			vfs: vfs.clone(),
			project,
			consent,
			scripts_only,
			validate_luau,
			validation_errors,
			place,
			game_id,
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
	scripts_only: Arc<AtomicBool>,
	validate_luau: Arc<AtomicBool>,
	validation_errors: Arc<Mutex<Vec<SyntaxIssue>>>,
	place: Arc<Mutex<Option<u64>>>,
	game_id: Arc<Mutex<Option<u64>>>,
}

impl Handler {
	#[profiling::function]
	fn on_vfs_event(&self, event: VfsEvent) {
		profiling::start_frame!();

		trace!("Received VFS event: {event:?}");

		let mut tree = lock!(self.tree);
		let path = event.path();

		let mut changes = {
			if BLACKLISTED_PATHS.iter().any(|blacklisted| path.ends_with(blacklisted)) {
				trace!("Processing of {path:?} aborted: blacklisted");
				return;
			}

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

			let mut changes = Changes::new();

			for id in ids {
				if let Some(processed) = read::process_changes(id, &mut tree, &self.vfs) {
					changes.extend(processed);
				}
			}

			changes
		};

		if self.scripts_only.load(Ordering::Relaxed) {
			changes = filter_changes_scripts_only(changes, &tree);
		}

		if !changes.is_empty() {
			if self.validate_luau.load(Ordering::Relaxed) {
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

			// Hard anti-cross-push guard: never auto-sync disk edits to an unbound published Studio place
			{
				let place = *lock!(self.place);
				let game = *lock!(self.game_id);
				if let Err((code, reason)) = lock!(self.project).check_strict_place_binding(place, game) {
					argon_warn!("[{code}] Auto-sync blocked: {reason}");
					return;
				}
			}

			trace!("Synced {} changes", changes.total());

			let result = self.queue.push(server::SyncChanges(changes), None);

			match result {
				Ok(()) => trace!("Added changes to the queue"),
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

				let scripts_only = self.scripts_only.load(Ordering::Relaxed);
				let old_details = ProjectDetails::from_project(&project, &tree).with_scripts_only(scripts_only);

				match project.reload() {
					Ok(project) => {
						info!("Project reloaded");

						let details = ProjectDetails::from_project(project, &tree).with_scripts_only(scripts_only);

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

		// Verify written paths actually exist on disk/VFS
		let mut verified_paths = Vec::new();
		for path in &tracker.written_paths {
			if self.vfs.is_file(path) {
				let display = path
					.strip_prefix(&workspace_dir)
					.unwrap_or(path)
					.to_string_lossy()
					.replace('\\', "/");
				verified_paths.push(display);
			} else {
				errors.push(format!("Post-write check failed: file missing on disk: {}", path.display()));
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
