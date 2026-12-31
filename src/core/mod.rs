use anyhow::{bail, Result};
use log::trace;
use rbx_dom_weak::{
	types::{Ref, Variant},
	ustr, Ustr,
};
use serde::Serialize;
use snapshot::AddedSnapshot;
use std::{
	collections::HashMap,
	fs::File,
	io::BufWriter,
	path::{Path, PathBuf},
	sync::{
		atomic::{AtomicBool, Ordering},
		Arc, Mutex, MutexGuard,
	},
	time::{Duration, Instant},
};

use self::{
	changes::Changes,
	consent::Consent,
	meta::{Meta, SourceEntry},
	processor::{read, Processor, WriteReport},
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

pub mod baseline;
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

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaytestLogEntry {
	#[serde(default)]
	pub ts: u64,
	#[serde(default)]
	pub role: String,
	#[serde(default)]
	pub level: String,
	#[serde(default)]
	pub msg: String,
	#[serde(default = "default_log_count")]
	pub count: usize,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub stack: Option<String>,
}

pub const MAX_LOG_LINE_CHARS: usize = 1000;

/// Truncates a captured log line safely to `<= max_chars` Unicode scalar values so
/// accidental recursive table prints (e.g. `AssemblyRootPart`) never bloat logs.
pub fn truncate_log_line(raw: &str, max_chars: usize) -> String {
	const SUFFIX: &str = "... <truncated>";
	let total_chars = raw.chars().count();
	if total_chars <= max_chars {
		return raw.to_owned();
	}
	let suffix_len = SUFFIX.chars().count();
	if max_chars <= suffix_len {
		return raw.chars().take(max_chars).collect();
	}
	let keep = max_chars - suffix_len;
	let mut out: String = raw.chars().take(keep).collect();
	out.push_str(SUFFIX);
	out
}

fn default_log_count() -> usize {
	1
}

pub struct Core {
	project: Arc<Mutex<Project>>,
	tree: Arc<Mutex<Tree>>,
	queue: Arc<Queue>,
	processor: Arc<Processor>,
	consent: Arc<Consent>,
	rpc: Arc<RpcBroker>,
	/// Place the last editor that subscribed (or tried to) was on
	place: Arc<Mutex<Option<u64>>>,
	/// Game (Universe) ID reported by Studio
	game_id: Arc<Mutex<Option<u64>>>,
	/// Last Studio execution state reported (`edit` or `play`)
	studio_mode: Mutex<String>,
	/// Whether Studio reported an active Team Create session
	team_create: AtomicBool,
	/// Whether this session restricts sync to scripts only
	scripts_only: Arc<AtomicBool>,
	/// Whether this session runs as a live-only Studio bridge with no local project on disk
	live_only: bool,
	/// Whether Luau syntax validation blocks broken scripts before push
	validate_luau: Arc<AtomicBool>,
	/// Latest Luau syntax errors preventing sync
	validation_errors: Arc<Mutex<Vec<SyntaxIssue>>>,
	/// Persistent warn/error log ring buffer captured from Playtest server/client bridges
	playtest_logs: Mutex<Vec<PlaytestLogEntry>>,
	/// Whether the Playtest Server's Client relay (RemoteEvent/RemoteFunction + RunContext=Client Script) is live
	client_relay_ready: AtomicBool,
	/// Last observed visual scene state (UI/Lighting/SurfaceAppearance) for drift tracking
	last_visual_state: Mutex<Option<serde_json::Value>>,
	/// Currently in-flight `/exec` requests keyed by execution mode (`edit`, `server`, `client`)
	active_execs: Mutex<HashMap<String, (String, Instant)>>,
	/// Timestamp of the last exec timeout per mode (cleared when any `/exec/result` arrives)
	last_exec_timeout: Mutex<HashMap<String, Instant>>,
	/// Whether an explicit `/pull` request is actively accepting Studio -> disk writes
	active_pull: AtomicBool,
	/// Accumulated verified write report for the active `/pull` request
	pull_write_report: Mutex<WriteReport>,
	/// Initial sync policy enforced on Studio connect (`studio-first`, `none`, or `disk-first`)
	initial_sync_mode: Arc<Mutex<String>>,
	/// Mutex serializing `.polaris/sync-baseline.json` reads/writes for this project
	baseline_lock: Arc<Mutex<()>>,
	/// Most recent watcher drift block(s) when Studio SHA != baseline SHA
	watcher_drift_blocks: Arc<Mutex<Vec<baseline::DriftedScript>>>,
	vfs: Arc<Vfs>,
}

pub struct PullSessionGuard<'a> {
	core: &'a Core,
}

impl Drop for PullSessionGuard<'_> {
	fn drop(&mut self) {
		self.core.active_pull.store(false, Ordering::SeqCst);
	}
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
		let place = Arc::new(Mutex::new(None));
		let game_id = Arc::new(Mutex::new(None));
		let initial_sync_mode = Arc::new(Mutex::new(String::from("none")));
		let baseline_lock = Arc::new(Mutex::new(()));
		let watcher_drift_blocks = Arc::new(Mutex::new(Vec::new()));
		let processor = Arc::new(Processor::new(
			queue.clone(),
			tree.clone(),
			vfs.clone(),
			project.clone(),
			consent.clone(),
			rpc.clone(),
			scripts_only.clone(),
			validate_luau.clone(),
			validation_errors.clone(),
			place.clone(),
			game_id.clone(),
			initial_sync_mode.clone(),
			baseline_lock.clone(),
			watcher_drift_blocks.clone(),
		));

		trace!("Core initialized successfully!");

		Ok(Core {
			project,
			tree,
			queue,
			processor,
			consent,
			rpc,
			place,
			game_id,
			studio_mode: Mutex::new(String::from("edit")),
			team_create: AtomicBool::new(false),
			scripts_only,
			live_only: false,
			validate_luau,
			validation_errors,
			playtest_logs: Mutex::new(Vec::new()),
			client_relay_ready: AtomicBool::new(false),
			last_visual_state: Mutex::new(None),
			active_execs: Mutex::new(HashMap::new()),
			last_exec_timeout: Mutex::new(HashMap::new()),
			active_pull: AtomicBool::new(false),
			pull_write_report: Mutex::new(WriteReport::default()),
			initial_sync_mode,
			baseline_lock,
			watcher_drift_blocks,
			vfs,
		})
	}

	/// Creates a zero-config live-only Core attached to Studio with no local project on disk.
	pub fn new_live() -> Result<Self> {
		let project = Project::live_only();
		let vfs = Arc::new(Vfs::new(false));
		let snapshot = Snapshot::new().with_name(&project.name).with_class("DataModel");
		let tree = Arc::new(Mutex::new(Tree::new(snapshot)));
		let queue = Arc::new(Queue::new());
		let consent = Arc::new(Consent::new());
		let rpc = Arc::new(RpcBroker::new());
		let scripts_only = Arc::new(AtomicBool::new(true));
		let validate_luau = Arc::new(AtomicBool::new(true));
		let validation_errors = Arc::new(Mutex::new(Vec::new()));
		let project = Arc::new(Mutex::new(project));
		let place = Arc::new(Mutex::new(None));
		let game_id = Arc::new(Mutex::new(None));
		let initial_sync_mode = Arc::new(Mutex::new(String::from("none")));
		let baseline_lock = Arc::new(Mutex::new(()));
		let watcher_drift_blocks = Arc::new(Mutex::new(Vec::new()));
		let processor = Arc::new(Processor::new(
			queue.clone(),
			tree.clone(),
			vfs.clone(),
			project.clone(),
			consent.clone(),
			rpc.clone(),
			scripts_only.clone(),
			validate_luau.clone(),
			validation_errors.clone(),
			place.clone(),
			game_id.clone(),
			initial_sync_mode.clone(),
			baseline_lock.clone(),
			watcher_drift_blocks.clone(),
		));

		Ok(Core {
			project,
			tree,
			queue,
			processor,
			consent,
			rpc,
			place,
			game_id,
			studio_mode: Mutex::new(String::from("edit")),
			team_create: AtomicBool::new(false),
			scripts_only,
			live_only: true,
			validate_luau,
			validation_errors,
			playtest_logs: Mutex::new(Vec::new()),
			client_relay_ready: AtomicBool::new(false),
			last_visual_state: Mutex::new(None),
			active_execs: Mutex::new(HashMap::new()),
			last_exec_timeout: Mutex::new(HashMap::new()),
			active_pull: AtomicBool::new(false),
			pull_write_report: Mutex::new(WriteReport::default()),
			initial_sync_mode,
			baseline_lock,
			watcher_drift_blocks,
			vfs,
		})
	}

	/// Creates an on-demand, non-watching Core for `project` sharing the live Studio
	/// connection (`queue`, `rpc`, `place`, `game_id`, `studio_mode`, `team_create`)
	/// from a `--live` bridge Core so `pull`, `diff`, `push`, `ship`, and `sync-file`
	/// operate directly over `polaris serve --live` with zero file-watcher.
	pub fn new_on_live_bridge(
		project: Project,
		live_core: &Core,
		scripts_only: bool,
		validate_luau: bool,
	) -> Result<Self> {
		let vfs = Vfs::new(false);
		let meta = Meta::from_project(&project);
		let snapshot = new_snapshot(&project.path, &meta.context, &vfs)?.expect(
			"Failed to snapshot root project. \
		Note that projects cannot be empty.",
		);

		let vfs = Arc::new(vfs);
		let tree = Arc::new(Mutex::new(Tree::new(snapshot)));
		let queue = live_core.queue.clone();
		let consent = Arc::new(Consent::new());
		consent.set_auto_accept(true);
		let rpc = live_core.rpc.clone();
		let scripts_only = Arc::new(AtomicBool::new(scripts_only));
		let validate_luau = Arc::new(AtomicBool::new(validate_luau));
		let validation_errors = Arc::new(Mutex::new(Vec::new()));
		let project = Arc::new(Mutex::new(project));
		let place = live_core.place.clone();
		let game_id = live_core.game_id.clone();
		let initial_sync_mode = Arc::new(Mutex::new(String::from("none")));
		let baseline_lock = Arc::new(Mutex::new(()));
		let watcher_drift_blocks = Arc::new(Mutex::new(Vec::new()));
		let processor = Arc::new(Processor::new(
			queue.clone(),
			tree.clone(),
			vfs.clone(),
			project.clone(),
			consent.clone(),
			rpc.clone(),
			scripts_only.clone(),
			validate_luau.clone(),
			validation_errors.clone(),
			place.clone(),
			game_id.clone(),
			initial_sync_mode.clone(),
			baseline_lock.clone(),
			watcher_drift_blocks.clone(),
		));

		Ok(Core {
			project,
			tree,
			queue,
			processor,
			consent,
			rpc,
			place,
			game_id,
			studio_mode: Mutex::new(live_core.studio_mode()),
			team_create: AtomicBool::new(live_core.team_create()),
			scripts_only,
			live_only: false,
			validate_luau,
			validation_errors,
			playtest_logs: Mutex::new(Vec::new()),
			client_relay_ready: AtomicBool::new(live_core.client_relay_ready()),
			last_visual_state: Mutex::new(None),
			active_execs: Mutex::new(HashMap::new()),
			last_exec_timeout: Mutex::new(HashMap::new()),
			active_pull: AtomicBool::new(false),
			pull_write_report: Mutex::new(WriteReport::default()),
			initial_sync_mode,
			baseline_lock,
			watcher_drift_blocks,
			vfs,
		})
	}

	pub fn begin_pull_session(&self) -> PullSessionGuard<'_> {
		*lock!(self.pull_write_report) = WriteReport::default();
		self.active_pull.store(true, Ordering::SeqCst);
		PullSessionGuard { core: self }
	}

	pub fn is_pull_active(&self) -> bool {
		self.active_pull.load(Ordering::SeqCst)
	}

	pub fn record_pull_write(&self, report: WriteReport) {
		lock!(self.pull_write_report).merge(report);
	}

	pub fn take_pull_write_report(&self) -> WriteReport {
		std::mem::take(&mut *lock!(self.pull_write_report))
	}

	pub fn live_only(&self) -> bool {
		self.live_only
	}

	pub fn initial_sync_mode(&self) -> String {
		lock!(self.initial_sync_mode).clone()
	}

	pub fn set_initial_sync_mode(&self, mode: impl Into<String>) {
		*lock!(self.initial_sync_mode) = mode.into();
	}

	pub fn has_baseline(&self) -> bool {
		if self.live_only {
			return false;
		}
		let workspace_dir = self.project().workspace_dir.clone();
		let _guard = lock!(self.baseline_lock);
		baseline::exists(&workspace_dir)
	}

	pub fn load_baseline(&self) -> Option<baseline::SyncBaseline> {
		if self.live_only {
			return None;
		}
		let workspace_dir = self.project().workspace_dir.clone();
		let _guard = lock!(self.baseline_lock);
		baseline::load(&workspace_dir)
	}

	pub fn watcher_drift_blocks(&self) -> Vec<baseline::DriftedScript> {
		lock!(self.watcher_drift_blocks).clone()
	}

	pub fn clear_watcher_drift_blocks(&self) {
		lock!(self.watcher_drift_blocks).clear();
	}

	/// Snapshots every tracked script in the current `Tree` into
	/// `<workspace_dir>/.polaris/sync-baseline.json`.
	pub fn record_baseline_from_tree(&self, source: &str) -> Result<usize> {
		if self.live_only {
			return Ok(0);
		}
		let entries = self.collect_script_hashes();
		let workspace_dir = self.project().workspace_dir.clone();
		let place_id = self.place();
		let mut b = baseline::SyncBaseline::new(source, place_id);
		for entry in &entries {
			b.upsert(&entry.file, Some(&entry.path), &entry.disk_hash);
		}
		let count = b.scripts.len();
		{
			let _guard = lock!(self.baseline_lock);
			baseline::save(&workspace_dir, &b)?;
		}
		self.clear_watcher_drift_blocks();
		Ok(count)
	}

	/// Incrementally updates specific entries in `.polaris/sync-baseline.json`
	/// without clobbering untouched scripts' recorded baselines.
	pub fn update_baseline_entries(
		&self,
		source: &str,
		upserts: &[(String, Option<String>, String)],
		removed_files: &[String],
	) -> Result<()> {
		if self.live_only || (upserts.is_empty() && removed_files.is_empty()) {
			return Ok(());
		}
		let workspace_dir = self.project().workspace_dir.clone();
		let place_id = self.place();
		let _guard = lock!(self.baseline_lock);
		let mut b = baseline::load(&workspace_dir).unwrap_or_else(|| baseline::SyncBaseline::new(source, place_id));
		b.touch(source, place_id);
		for (file, inst_path, sha) in upserts {
			b.upsert(file, inst_path.as_deref(), sha);
		}
		for file in removed_files {
			b.remove_file(file);
		}
		baseline::save(&workspace_dir, &b)
	}

	/// Collects all tracked script entries keyed by their `Ref`.
	pub fn collect_script_entries_by_ref(&self) -> HashMap<Ref, crate::server::VerifySyncEntry> {
		self.collect_script_hashes()
			.into_iter()
			.map(|entry| (entry.id, entry))
			.collect()
	}

	/// Hard guard enforced before pushing/auto-syncing to Studio.
	pub fn check_write_place_binding(&self) -> Result<(), (&'static str, String)> {
		if self.live_only {
			return Ok(());
		}
		let place = *lock!(self.place);
		let game = *lock!(self.game_id);
		self.project().check_strict_place_binding(place, game)
	}

	pub fn swap_last_visual_state(&self, next: serde_json::Value) -> Option<serde_json::Value> {
		let mut guard = lock!(self.last_visual_state);
		guard.replace(next)
	}

	/// Attempts to reserve an execution slot for `mode`. Returns `Err(elapsed)` if
	/// another `/exec` request is currently in-flight for the same mode.
	pub fn try_begin_exec(&self, mode: &str, request_id: &str) -> Result<(), Duration> {
		let mut map = lock!(self.active_execs);
		if let Some((_, started)) = map.get(mode) {
			return Err(started.elapsed());
		}
		map.insert(mode.to_owned(), (request_id.to_owned(), Instant::now()));
		Ok(())
	}

	pub fn end_exec(&self, mode: &str, request_id: &str) {
		let mut map = lock!(self.active_execs);
		if map.get(mode).is_some_and(|(id, _)| id == request_id) {
			map.remove(mode);
		}
	}

	pub fn note_exec_timeout(&self, mode: &str) {
		lock!(self.last_exec_timeout).insert(mode.to_owned(), Instant::now());
	}

	pub fn clear_exec_timeout(&self, mode: &str) {
		lock!(self.last_exec_timeout).remove(mode);
	}

	pub fn recent_exec_timeout_age(&self, mode: &str) -> Option<Duration> {
		let map = lock!(self.last_exec_timeout);
		map.get(mode)
			.map(Instant::elapsed)
			.filter(|age| *age <= Duration::from_secs(30))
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

	/// Reloads `place_ids`, `game_id`, and `name` from the project JSON file on disk
	/// without interrupting the VFS watcher or connected Studio clients.
	pub fn reload_project_binding(&self) -> Result<(Vec<u64>, Option<u64>)> {
		if self.live_only {
			return Ok((Vec::new(), None));
		}
		let path = self.project().path.clone();
		let fresh = Project::load(&path)?;
		let mut proj = self.project();
		proj.place_ids = fresh.place_ids.clone();
		proj.game_id = fresh.game_id;
		proj.name = fresh.name;
		Ok((proj.place_ids.clone(), proj.game_id))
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

	pub fn client_relay_ready(&self) -> bool {
		self.client_relay_ready.load(Ordering::Relaxed)
	}

	pub fn set_client_relay_ready(&self, ready: bool) {
		self.client_relay_ready.store(ready, Ordering::Relaxed);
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

	pub fn record_playtest_logs(&self, role: &str, entries: Vec<PlaytestLogEntry>, clear_first: bool) {
		const MAX_PLAYTEST_LOGS: usize = 250;
		let mut buf = lock!(self.playtest_logs);
		if clear_first {
			buf.clear();
		}
		for mut entry in entries {
			if entry.role.is_empty() {
				entry.role = role.to_owned();
			}
			if entry.count == 0 {
				entry.count = 1;
			}
			entry.msg = truncate_log_line(&entry.msg, MAX_LOG_LINE_CHARS);
			if let Some(ref st) = entry.stack {
				entry.stack = Some(truncate_log_line(st, MAX_LOG_LINE_CHARS));
			}
			if let Some(pos) = buf
				.iter()
				.position(|e| e.role == entry.role && e.level == entry.level && e.msg == entry.msg)
			{
				let mut existing = buf.remove(pos);
				existing.count = existing.count.saturating_add(entry.count);
				if entry.ts > existing.ts {
					existing.ts = entry.ts;
				}
				if existing.stack.is_none() && entry.stack.is_some() {
					existing.stack = entry.stack;
				}
				buf.push(existing);
			} else {
				buf.push(entry);
				if buf.len() > MAX_PLAYTEST_LOGS {
					let drop_n = buf.len() - MAX_PLAYTEST_LOGS;
					buf.drain(0..drop_n);
				}
			}
		}
	}

	pub fn has_playtest_logs(&self) -> bool {
		!lock!(self.playtest_logs).is_empty()
	}

	pub fn query_playtest_logs(
		&self,
		level: &str,
		limit: usize,
		contains: Option<&str>,
		role_filter: Option<&str>,
		clear: bool,
	) -> serde_json::Value {
		let lvl = level.to_lowercase();
		let needle = contains.filter(|s| !s.is_empty()).map(str::to_lowercase);
		let max_items = limit.clamp(1, 250);

		let mut buf = lock!(self.playtest_logs);
		let total_buffered = buf.len();
		let matched: Vec<&PlaytestLogEntry> = buf
			.iter()
			.filter(|entry| {
				if let Some(rf) = role_filter {
					if !entry.role.eq_ignore_ascii_case(rf) {
						return false;
					}
				}
				let pass_level = match lvl.as_str() {
					"error" => entry.level == "error",
					"warn" => entry.level == "warn" || entry.level == "error",
					_ => true,
				};
				if !pass_level {
					return false;
				}
				if let Some(ref n) = needle {
					let in_msg = entry.msg.to_lowercase().contains(n);
					let in_stack = entry.stack.as_deref().is_some_and(|s| s.to_lowercase().contains(n));
					if !in_msg && !in_stack {
						return false;
					}
				}
				true
			})
			.collect();

		let total_matched = matched.len();
		let start = total_matched.saturating_sub(max_items);
		let logs: Vec<serde_json::Value> = matched[start..]
			.iter()
			.map(|e| {
				let mut obj = serde_json::Map::new();
				obj.insert("ts".into(), serde_json::json!(e.ts));
				obj.insert("role".into(), serde_json::json!(e.role));
				obj.insert("level".into(), serde_json::json!(e.level));
				obj.insert("msg".into(), serde_json::json!(e.msg));
				if e.count > 1 {
					obj.insert("count".into(), serde_json::json!(e.count));
				}
				if let Some(ref st) = e.stack {
					obj.insert("stack".into(), serde_json::json!(st));
				}
				serde_json::Value::Object(obj)
			})
			.collect();

		let truncated = total_matched > logs.len();
		if clear {
			buf.clear();
		}

		let mut out = serde_json::json!({
			"ok": true,
			"source": "lastPlaytest",
			"level": lvl,
			"totalBuffered": total_buffered,
			"totalMatched": total_matched,
			"truncated": truncated,
			"logs": logs,
		});
		drop(buf);
		self.enrich_log_value(&mut out);
		out
	}

	/// Maps a Roblox DataModel path (e.g. `ServerScriptService.Combat.Hitbox`,
	/// or runtime Playtest paths like `Players.Player1.PlayerScripts.Client.Main`)
	/// to its relative workspace file path (e.g. `src/Server/Combat/Hitbox.server.luau`).
	pub fn resolve_studio_path_to_file(&self, studio_path: &str) -> Option<String> {
		if self.live_only {
			return None;
		}
		let cleaned = studio_path
			.trim()
			.trim_start_matches("game.")
			.trim_start_matches("game/");
		if cleaned.is_empty() {
			return None;
		}

		let lookup = |segments: &[&str]| -> Option<String> {
			let tree = self.tree();
			let workspace_dir = self.project().workspace_dir.clone();
			let mut cur = tree.root_ref();
			for seg in segments {
				if seg.is_empty() {
					continue;
				}
				let inst = tree.get_instance(cur)?;
				let next = inst
					.children()
					.iter()
					.copied()
					.find(|&cid| tree.get_instance(cid).is_some_and(|c| c.name == *seg))?;
				cur = next;
			}
			let meta = tree.get_meta(cur)?;
			let paths = meta.source.paths();
			let path = paths.first()?;
			let rel = path
				.strip_prefix(&workspace_dir)
				.unwrap_or(path)
				.to_string_lossy()
				.replace('\\', "/");
			Some(rel)
		};

		let segs: Vec<&str> = cleaned.split(['.', '/']).filter(|s| !s.is_empty()).collect();
		if segs.is_empty() {
			return None;
		}

		if let Some(hit) = lookup(&segs) {
			return Some(hit);
		}

		// Map Playtest runtime client containers back to edit-time Starter* containers
		if segs.len() >= 4 && segs[0] == "Players" {
			let mapped: Option<Vec<&str>> = match segs[2] {
				"PlayerScripts" => {
					let mut v = vec!["StarterPlayer", "StarterPlayerScripts"];
					v.extend_from_slice(&segs[3..]);
					Some(v)
				}
				"PlayerGui" => {
					let mut v = vec!["StarterGui"];
					v.extend_from_slice(&segs[3..]);
					Some(v)
				}
				"Backpack" => {
					let mut v = vec!["StarterPack"];
					v.extend_from_slice(&segs[3..]);
					Some(v)
				}
				_ => None,
			};
			if let Some(m) = mapped {
				if let Some(hit) = lookup(&m) {
					return Some(hit);
				}
			}
		}

		// Character scripts at runtime live under Workspace.<PlayerName>.<Script>
		if segs.len() >= 3 && segs[0] == "Workspace" {
			let mut v = vec!["StarterPlayer", "StarterCharacterScripts"];
			v.extend_from_slice(&segs[2..]);
			if let Some(hit) = lookup(&v) {
				return Some(hit);
			}
		}

		None
	}

	/// Reads a 3-line source context window centered on `target_line` (1-based) from disk.
	pub fn read_source_context(&self, rel_disk_path: &str, target_line: usize) -> Vec<String> {
		if target_line == 0 || self.live_only {
			return Vec::new();
		}
		let full_path = {
			let ws = &self.project().workspace_dir;
			let p = Path::new(rel_disk_path);
			if p.is_absolute() {
				p.to_path_buf()
			} else {
				ws.join(p)
			}
		};
		let Ok(content) = std::fs::read_to_string(&full_path) else {
			return Vec::new();
		};
		let lines: Vec<&str> = content.lines().collect();
		if lines.is_empty() || target_line > lines.len() {
			return Vec::new();
		}
		let start = target_line.saturating_sub(1).max(1);
		let end = (target_line + 1).min(lines.len());
		let mut out = Vec::with_capacity(end - start + 1);
		for ln in start..=end {
			let marker = if ln == target_line { ">" } else { " " };
			let text = lines[ln - 1];
			let trimmed = if text.len() > 160 { &text[..160] } else { text };
			out.push(format!("{marker}{ln}: {trimmed}"));
		}
		out
	}

	/// Resolves every DataModel script reference line in `text` (multiline stacktrace or error)
	/// to its real `diskPath`, line number, and 3 lines of source context.
	pub fn map_stacktrace(&self, text: &str) -> Vec<crate::core::rpc::MappedStackFrame> {
		if self.live_only || text.is_empty() {
			return Vec::new();
		}

		let mut frames: Vec<crate::core::rpc::MappedStackFrame> = Vec::new();
		let mut seen: std::collections::HashSet<(String, Option<usize>)> = std::collections::HashSet::new();

		let mut push_frame = |studio_path: &str, line: Option<usize>| {
			if let Some(disk_path) = self.resolve_studio_path_to_file(studio_path) {
				if seen.insert((disk_path.clone(), line)) {
					let context = line
						.map(|ln| self.read_source_context(&disk_path, ln))
						.unwrap_or_default();
					frames.push(crate::core::rpc::MappedStackFrame {
						studio_path: studio_path.to_owned(),
						disk_path,
						line,
						context,
					});
				}
			}
		};

		const ROOTS: &[&str] = &[
			"ServerScriptService.",
			"ReplicatedStorage.",
			"ReplicatedFirst.",
			"StarterPlayer.",
			"StarterGui.",
			"StarterPack.",
			"ServerStorage.",
			"Workspace.",
			"Players.",
		];

		for raw_line in text.lines() {
			// Pattern 1: Script 'ServerScriptService.Foo.Bar', Line 42
			if let Some(start) = raw_line.find("Script '") {
				let rest = &raw_line[start + 8..];
				if let Some(end) = rest.find('\'') {
					let path = &rest[..end];
					let line_num = rest[end + 1..].find("Line ").and_then(|pos| {
						let digits: String = rest[end + 1 + pos + 5..]
							.chars()
							.take_while(|c| c.is_ascii_digit())
							.collect();
						digits.parse::<usize>().ok()
					});
					push_frame(path, line_num);
					continue;
				}
			}

			// Pattern 2: ServerScriptService.Foo.Bar:42: message (or Players.P1.PlayerScripts.X:18)
			for root in ROOTS {
				let mut search_from = 0usize;
				while let Some(rel) = raw_line[search_from..].find(root) {
					let pos = search_from + rel;
					let rest = &raw_line[pos..];
					let end = rest
						.find(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-'))
						.unwrap_or(rest.len());
					let candidate = &rest[..end];
					let after = &rest[end..];
					let line_num = after.strip_prefix(':').and_then(|after_colon| {
						let digits: String = after_colon.chars().take_while(|c| c.is_ascii_digit()).collect();
						digits.parse::<usize>().ok()
					});
					push_frame(candidate, line_num);
					search_from = pos + end.max(root.len());
				}
			}
		}

		frames
	}

	/// Scans a Roblox log message or stack frame for `Service.Path.Script:Line` or
	/// `Script 'Service.Path.Script', Line N` and returns `local/file.luau:Line`.
	pub fn extract_local_file_hint(&self, text: &str) -> Option<String> {
		let frames = self.map_stacktrace(text);
		let first = frames.first()?;
		match first.line {
			Some(ln) => Some(format!("{}:{ln}", first.disk_path)),
			None => Some(first.disk_path.clone()),
		}
	}

	/// Enriches an `ExecResult` in-place with `mapped_stack` frames resolved from
	/// `error` and `traceback`.
	pub fn enrich_exec_result(&self, res: &mut crate::core::rpc::ExecResult) {
		if self.live_only || !res.mapped_stack.is_empty() {
			return;
		}
		let mut combined = String::new();
		if let Some(ref err) = res.error {
			combined.push_str(err);
			combined.push('\n');
		}
		if let Some(ref tb) = res.traceback {
			combined.push_str(tb);
		}
		if !combined.is_empty() {
			res.mapped_stack = self.map_stacktrace(&combined);
		}
	}

	/// Enriches `logs` / `recentErrors` / `serverErrors` / `clientErrors` / `health.logs.recent`
	/// JSON arrays in-place with safe <= 1000-char line truncation and (when not live_only)
	/// local disk `file`, `diskPath`, `line`, 3-line `context`, and full `mappedStack`.
	pub fn enrich_log_value(&self, val: &mut serde_json::Value) {
		let enrich_array = |arr: &mut Vec<serde_json::Value>| {
			for item in arr.iter_mut() {
				if let Some(obj) = item.as_object_mut() {
					// Always enforce safe <= 1000-char truncation on captured lines
					for field in ["msg", "message", "stack"] {
						if let Some(raw) = obj.get(field).and_then(|v| v.as_str()) {
							let capped = truncate_log_line(raw, MAX_LOG_LINE_CHARS);
							if capped.len() != raw.len() {
								obj.insert(field.to_owned(), serde_json::Value::String(capped));
							}
						}
					}
					if self.live_only {
						continue;
					}
					let mut combined = String::new();
					if let Some(msg) = obj.get("msg").and_then(|v| v.as_str()) {
						combined.push_str(msg);
						combined.push('\n');
					}
					if let Some(st) = obj.get("stack").and_then(|v| v.as_str()) {
						combined.push_str(st);
					}
					let frames = self.map_stacktrace(&combined);
					if let Some(first) = frames.first() {
						let file_label = match first.line {
							Some(ln) => format!("{}:{ln}", first.disk_path),
							None => first.disk_path.clone(),
						};
						obj.entry("file".to_owned())
							.or_insert_with(|| serde_json::Value::String(file_label));
						obj.insert("diskPath".into(), serde_json::Value::String(first.disk_path.clone()));
						if let Some(ln) = first.line {
							obj.insert("line".into(), serde_json::json!(ln));
						}
						if !first.context.is_empty() {
							obj.insert("context".into(), serde_json::json!(first.context));
						}
						obj.insert("mappedStack".into(), serde_json::json!(frames));
					}
				}
			}
		};

		if let Some(obj) = val.as_object_mut() {
			for key in ["logs", "recentErrors", "serverErrors", "clientErrors", "warnings"] {
				if let Some(arr) = obj.get_mut(key).and_then(|v| v.as_array_mut()) {
					enrich_array(arr);
				}
			}
			if let Some(recent) = obj
				.get_mut("health")
				.and_then(|h| h.get_mut("logs"))
				.and_then(|l| l.get_mut("recent"))
				.and_then(|v| v.as_array_mut())
			{
				enrich_array(recent);
			}
		}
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

	/// Runs offline Roblox lints (client->server access, server client-only APIs,
	/// deprecated APIs, unbounded loops, broken static requires, and require cycles).
	pub fn lint_project_luau(&self) -> Vec<crate::luau_check::LintWarning> {
		let workspace_dir = self.project().workspace_dir.clone();
		let tree = self.tree();
		let mut warnings = Vec::new();
		let mut req_graph: RequireGraph = HashMap::new();
		lint_tree_walk(&tree, tree.root_ref(), &workspace_dir, &mut warnings, &mut req_graph);
		detect_require_cycles(&tree, &req_graph, &workspace_dir, &mut warnings);
		warnings
	}

	/// Builds a compact `file <-> robloxPath` project map for AI tools.
	pub fn collect_project_map(
		&self,
		scripts_only: bool,
		filter: Option<&str>,
		max_entries: usize,
		compact: bool,
	) -> serde_json::Value {
		let workspace_dir = self.project().workspace_dir.clone();
		let project_name = self.project().name.clone();
		let tree = self.tree();
		let needle = filter.map(|s| s.to_ascii_lowercase());
		let mut entries = Vec::new();
		let mut lines = Vec::new();
		let mut total = 0usize;

		#[allow(clippy::too_many_arguments)]
		fn walk_map(
			tree: &Tree,
			id: Ref,
			prefix: &str,
			workspace_dir: &Path,
			scripts_only: bool,
			needle: Option<&str>,
			max_entries: usize,
			compact: bool,
			total: &mut usize,
			entries: &mut Vec<serde_json::Value>,
			lines: &mut Vec<String>,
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

			if id != tree.root_ref() && (!scripts_only || util::is_script(&inst.class)) {
				if let Some(meta) = tree.get_meta(id) {
					if let Some(path) = meta.source.paths().first() {
						let file = path
							.strip_prefix(workspace_dir)
							.unwrap_or(path)
							.to_string_lossy()
							.replace('\\', "/");
						let matched = needle.is_none_or(|n| {
							file.to_ascii_lowercase().contains(n) || next_prefix.to_ascii_lowercase().contains(n)
						});
						if matched {
							*total += 1;
							if compact {
								if lines.len() < max_entries {
									lines.push(format!("{file} -> {next_prefix} [{}]", inst.class.as_str()));
								}
							} else if entries.len() < max_entries {
								entries.push(serde_json::json!({
									"file": file,
									"robloxPath": next_prefix,
									"class": inst.class.as_str(),
								}));
							}
						}
					}
				}
			}

			for &child in inst.children() {
				walk_map(
					tree,
					child,
					&next_prefix,
					workspace_dir,
					scripts_only,
					needle,
					max_entries,
					compact,
					total,
					entries,
					lines,
				);
			}
		}

		walk_map(
			&tree,
			tree.root_ref(),
			"",
			&workspace_dir,
			scripts_only,
			needle.as_deref(),
			max_entries,
			compact,
			&mut total,
			&mut entries,
			&mut lines,
		);

		if compact {
			let shown = lines.len();
			let mut obj = serde_json::Map::new();
			obj.insert("ok".into(), serde_json::json!(true));
			obj.insert("project".into(), serde_json::json!(project_name));
			obj.insert("total".into(), serde_json::json!(total));
			if total > shown {
				obj.insert("truncated".into(), serde_json::json!(true));
			}
			obj.insert("map".into(), serde_json::json!(lines.join("\n")));
			serde_json::Value::Object(obj)
		} else {
			serde_json::json!({
				"ok": true,
				"project": project_name,
				"total": total,
				"truncated": total > entries.len(),
				"entries": entries,
			})
		}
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

	/// Finds the instance Ref corresponding to a file path on disk in O(1) without
	/// per-entry filesystem syscalls.
	pub fn find_ref_for_path(&self, target: &Path) -> Option<Ref> {
		let tree = self.tree();

		if let Some(ids) = tree.get_ids(target) {
			if let Some(&id) = ids.first() {
				return Some(id);
			}
		}

		if let Some(ids) = tree.get_ids_normalized(target) {
			if let Some(&id) = ids.first() {
				return Some(id);
			}
		}

		// Symlink / junction fallback: canonicalize target once and retry O(1) index
		if let Ok(canonical_target) = target.canonicalize() {
			if let Some(ids) = tree.get_ids_normalized(&canonical_target) {
				if let Some(&id) = ids.first() {
					return Some(id);
				}
			}
		}

		None
	}

	/// Returns the Roblox DataModel path (`ServerScriptService.Foo.Bar`) for a `Ref`.
	pub fn instance_path_for_ref(&self, id: Ref) -> Option<String> {
		let tree = self.tree();
		let root = tree.root_ref();
		let mut parts = Vec::new();
		let mut cur = id;
		let mut hops = 0usize;
		while cur != root && hops < 128 {
			let inst = tree.get_instance(cur)?;
			parts.push(inst.name.clone());
			cur = inst.parent();
			if cur.is_none() {
				break;
			}
			hops += 1;
		}
		if parts.is_empty() {
			return None;
		}
		parts.reverse();
		Some(parts.join("."))
	}

	/// Returns true when the given instance `Ref` points to a Luau script class.
	pub fn is_script_ref(&self, id: Ref) -> bool {
		let tree = self.tree();
		tree.get_instance(id).is_some_and(|inst| util::is_script(&inst.class))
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

	/// Collects SHA-256 verification entries ONLY for scripts touched in `changes`
	/// so incremental pushes avoid re-hashing/re-compiling the entire project.
	pub fn collect_changes_script_hashes(&self, changes: &Changes) -> Vec<crate::server::VerifySyncEntry> {
		use std::collections::HashSet;

		fn collect_snap_ids(snap: &Snapshot, ids: &mut HashSet<Ref>) {
			if util::is_script(&snap.class) {
				ids.insert(snap.id);
			}
			for child in &snap.children {
				collect_snap_ids(child, ids);
			}
		}

		let mut touched = HashSet::new();
		for added in &changes.additions {
			if util::is_script(&added.class) {
				touched.insert(added.id);
			}
			for child in &added.children {
				collect_snap_ids(child, &mut touched);
			}
		}
		for updated in &changes.updates {
			touched.insert(updated.id);
		}

		if touched.is_empty() {
			return Vec::new();
		}

		self.collect_script_hashes()
			.into_iter()
			.filter(|entry| touched.contains(&entry.id))
			.collect()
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

		fn walk_snap(snap: &Snapshot, workspace_dir: &Path, out: &mut Vec<crate::server::CompileCheckScript>) {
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
		self.build_script_reconcile_changes_detailed(ids, &[])
	}

	/// Builds both `UpdatedSnapshot`s (for `hash_mismatch` scripts) and
	/// `AddedSnapshot`s (for `missing_in_studio` scripts) from disk/tree.
	pub fn build_script_reconcile_changes_detailed(&self, update_ids: &[Ref], add_ids: &[Ref]) -> Changes {
		let tree = self.tree();
		let scripts_only = self.scripts_only();
		let mut changes = Changes::new();

		for &id in update_ids {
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

		for &id in add_ids {
			let Some(inst) = tree.get_instance(id) else {
				continue;
			};
			if !util::is_script(&inst.class) {
				continue;
			}
			let mut meta = tree.get_meta(id).cloned().unwrap_or_default();
			if scripts_only {
				meta.keep_unknowns = true;
			}
			let snap = Snapshot::new()
				.with_id(inst.referent())
				.with_name(&inst.name)
				.with_class(&inst.class)
				.with_properties(inst.properties.clone())
				.with_meta(meta);
			changes.add(snap, inst.parent());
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

				let is_project_mount = matches!(
					meta.source.get(),
					meta::SourceKind::Project(_, _, node, _) if node.path.is_some()
				);

				if scripts_only
					&& !util::is_script(&child.class)
					&& !util::is_service(&child.class)
					&& !is_project_mount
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

type RequireGraph = HashMap<Ref, Vec<(Ref, usize, Option<String>)>>;

fn lint_tree_walk(
	tree: &Tree,
	id: Ref,
	workspace_dir: &Path,
	warnings: &mut Vec<crate::luau_check::LintWarning>,
	req_graph: &mut RequireGraph,
) {
	let Some(inst) = tree.get_instance(id) else {
		return;
	};

	if util::is_script(&inst.class) {
		if let Some(Variant::String(source)) = inst.properties.get(&ustr("Source")) {
			let file = tree.get_meta(id).and_then(|m| {
				m.source.paths().first().map(|p| {
					p.strip_prefix(workspace_dir)
						.unwrap_or(p)
						.to_string_lossy()
						.replace('\\', "/")
				})
			});
			let is_client = inst.class == "LocalScript";
			let is_server = inst.class == "Script";
			warnings.extend(luau_check::lint_luau_source_with_role(
				source,
				file.as_deref(),
				is_client,
				is_server,
			));

			for req in luau_check::extract_static_requires(source) {
				let mut cur = if req.root_is_script { id } else { tree.root_ref() };
				let mut missing_seg: Option<&str> = None;
				let mut resolved_ok = true;

				for seg in &req.segments {
					if seg == "Parent" {
						let Some(cur_inst) = tree.get_instance(cur) else {
							missing_seg = None;
							resolved_ok = false;
							break;
						};
						let parent = cur_inst.parent();
						if parent.is_none() || parent == tree.root_ref() {
							missing_seg = None;
							resolved_ok = false;
							break;
						}
						cur = parent;
						continue;
					}

					let Some(cur_inst) = tree.get_instance(cur) else {
						resolved_ok = false;
						break;
					};
					let found = cur_inst
						.children()
						.iter()
						.copied()
						.find(|&child_id| tree.get_instance(child_id).is_some_and(|c| c.name == *seg));
					if let Some(next_id) = found {
						cur = next_id;
					} else {
						resolved_ok = false;
						let is_disk_managed = tree.get_meta(cur).is_some_and(|m| !m.source.paths().is_empty());
						if is_disk_managed {
							missing_seg = Some(seg.as_str());
						}
						break;
					}
				}

				if resolved_ok && cur != id {
					req_graph.entry(id).or_default().push((cur, req.line, file.clone()));
				} else if let Some(seg) = missing_seg {
					warnings.push(crate::luau_check::LintWarning {
						file: file.clone(),
						line: req.line,
						rule: String::from("unresolved-require"),
						message: format!(
							"Static require '{}' references missing child '{}' not found in project tree",
							req.raw, seg
						),
					});
				}
			}
		}
	}

	for &child in inst.children() {
		lint_tree_walk(tree, child, workspace_dir, warnings, req_graph);
	}
}

fn detect_require_cycles(
	tree: &Tree,
	graph: &RequireGraph,
	workspace_dir: &Path,
	warnings: &mut Vec<crate::luau_check::LintWarning>,
) {
	let mut state: HashMap<Ref, u8> = HashMap::new();
	let mut stack: Vec<Ref> = Vec::new();
	let mut reported: std::collections::HashSet<(Ref, Ref)> = std::collections::HashSet::new();

	#[allow(clippy::too_many_arguments)]
	fn dfs(
		u: Ref,
		tree: &Tree,
		graph: &RequireGraph,
		workspace_dir: &Path,
		state: &mut HashMap<Ref, u8>,
		stack: &mut Vec<Ref>,
		reported: &mut std::collections::HashSet<(Ref, Ref)>,
		warnings: &mut Vec<crate::luau_check::LintWarning>,
	) {
		state.insert(u, 1);
		stack.push(u);
		if let Some(edges) = graph.get(&u) {
			for (v, line, file) in edges {
				match state.get(v).copied().unwrap_or(0) {
					0 => dfs(*v, tree, graph, workspace_dir, state, stack, reported, warnings),
					1 if reported.insert((u, *v)) => {
						let cycle_names: Vec<String> = stack
							.iter()
							.skip_while(|&&node| node != *v)
							.chain(std::iter::once(v))
							.map(|&node| {
								tree.get_instance(node)
									.map(|i| i.name.clone())
									.unwrap_or_else(|| String::from("?"))
							})
							.collect();
						let file_hint = file.clone().or_else(|| {
							tree.get_meta(u).and_then(|m| {
								m.source.paths().first().map(|p| {
									p.strip_prefix(workspace_dir)
										.unwrap_or(p)
										.to_string_lossy()
										.replace('\\', "/")
								})
							})
						});
						warnings.push(crate::luau_check::LintWarning {
							file: file_hint,
							line: *line,
							rule: String::from("require-cycle"),
							message: format!("Circular require detected: {}", cycle_names.join(" -> ")),
						});
					}
					_ => {}
				}
			}
		}
		stack.pop();
		state.insert(u, 2);
	}

	let mut roots: Vec<Ref> = graph.keys().copied().collect();
	roots.sort_by_key(|r| tree.get_instance(*r).map(|i| i.name.clone()).unwrap_or_default());
	for node in roots {
		if state.get(&node).copied().unwrap_or(0) == 0 {
			dfs(
				node,
				tree,
				graph,
				workspace_dir,
				&mut state,
				&mut stack,
				&mut reported,
				warnings,
			);
		}
	}
}

fn prune_snapshot_scripts_only(mut snapshot: Snapshot) -> Option<Snapshot> {
	let is_self_script = util::is_script(&snapshot.class);
	snapshot.children = snapshot
		.children
		.into_iter()
		.filter_map(prune_snapshot_scripts_only)
		.collect();
	if is_self_script || !snapshot.children.is_empty() {
		Some(snapshot)
	} else {
		None
	}
}

pub fn filter_changes_scripts_only(changes: Changes, tree: &Tree) -> Changes {
	let mut filtered = Changes::new();

	for mut added in changes.additions {
		let is_self_script = util::is_script(&added.class);
		added.children = added
			.children
			.into_iter()
			.filter_map(prune_snapshot_scripts_only)
			.collect();
		if is_self_script || !added.children.is_empty() {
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

#[cfg(test)]
mod stacktrace_tests {
	use super::*;
	use std::fs;

	#[test]
	fn maps_server_and_runtime_client_stacktraces_with_context() {
		let dir = std::env::temp_dir().join(format!("polaris_stack_test_{}", std::process::id()));
		let _ = fs::remove_dir_all(&dir);
		fs::create_dir_all(dir.join("src/Server")).unwrap();
		fs::create_dir_all(dir.join("src/Client")).unwrap();

		fs::write(
			dir.join("src/Server/CombatService.server.luau"),
			"local a = 1\nlocal b = nil.boom\nreturn a\n",
		)
		.unwrap();
		fs::write(
			dir.join("src/Client/HudController.client.luau"),
			"local ui = script.Parent\nui.Missing.Visible = true\nprint('done')\n",
		)
		.unwrap();
		fs::write(
			dir.join("default.project.json"),
			r#"{
				"name": "TestGame",
				"tree": {
					"$className": "DataModel",
					"ServerScriptService": {
						"$className": "ServerScriptService",
						"Server": { "$path": "src/Server" }
					},
					"StarterPlayer": {
						"$className": "StarterPlayer",
						"StarterPlayerScripts": {
							"$className": "StarterPlayerScripts",
							"Client": { "$path": "src/Client" }
						}
					}
				}
			}"#,
		)
		.unwrap();

		let project = Project::load(&dir.join("default.project.json")).unwrap();
		let core = Core::new(project, false).unwrap();

		let trace = "ServerScriptService.Server.CombatService:2: attempt to index nil\nPlayers.Player1.PlayerScripts.Client.HudController:2: Missing is not a valid member";
		let frames = core.map_stacktrace(trace);
		assert_eq!(frames.len(), 2, "frames: {frames:?}");
		assert_eq!(frames[0].disk_path, "src/Server/CombatService.server.luau");
		assert_eq!(frames[0].line, Some(2));
		assert_eq!(frames[0].context.len(), 3);
		assert!(frames[0].context[1].starts_with(">2: "));

		assert_eq!(frames[1].disk_path, "src/Client/HudController.client.luau");
		assert_eq!(frames[1].line, Some(2));
		assert_eq!(frames[1].context.len(), 3);

		let _ = fs::remove_dir_all(&dir);
	}
}
