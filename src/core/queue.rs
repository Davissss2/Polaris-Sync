use anyhow::{bail, Result};
use colored::Colorize;
use crossbeam_channel::{Receiver, Sender};
use std::{
	collections::HashMap,
	sync::{
		atomic::{AtomicBool, AtomicU64, Ordering},
		RwLock,
	},
	time::{SystemTime, UNIX_EPOCH},
};

use crate::{
	argon_warn,
	config::Config,
	constants::{MAX_QUEUED_MESSAGES, QUEUE_TIMEOUT},
	core::changes::Changes,
	server::{self, Message},
};

/// A client that has not polled in this long is gone: Studio was closed or
/// reloaded without unsubscribing. Must stay strictly above `QUEUE_TIMEOUT`
/// (20s) so an active `/read` long-poll can never expire mid-wait.
const CLIENT_TIMEOUT_MS: u64 = 35_000;

/// Playtest `server` / `client` bridges can experience multi-second frame
/// hitches while heavy Team Create maps replicate MeshParts and textures.
const PLAYTEST_BRIDGE_TIMEOUT_MS: u64 = 90_000;

/// While Studio is running a Playtest, the Edit DataModel pauses long-polling;
/// keeping its queue alive avoids losing disk edits made during Playtest.
const PLAYTEST_TIMEOUT_MS: u64 = 600_000;

fn now_ms() -> u64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map(|elapsed| elapsed.as_millis() as u64)
		.unwrap_or(0)
}

macro_rules! read {
	($rwlock:expr) => {
		$rwlock.read().unwrap()
	};
}

macro_rules! write {
	($rwlock:expr) => {
		$rwlock.write().unwrap()
	};
}

#[derive(Debug)]
struct Listener {
	pub id: u32,
	pub name: String,
	pub role: String,
	pub is_internal: bool,
	pub in_playtest: AtomicBool,
	pub last_seen: AtomicU64,
}

#[derive(Debug)]
struct Channel {
	sender: Sender<Message>,
	receiver: Receiver<Message>,
}

#[derive(Debug)]
pub struct Queue {
	queues: RwLock<HashMap<u32, Channel>>,
	listeners: RwLock<Vec<Listener>>,
	unsynced_changes: RwLock<usize>,
	/// Disk changes made while Studio is in Playtest; flushed automatically on return to Edit.
	playtest_deferred: RwLock<Vec<Changes>>,
}

impl Queue {
	pub fn new() -> Self {
		Self {
			queues: RwLock::new(HashMap::new()),
			listeners: RwLock::new(Vec::new()),
			unsynced_changes: RwLock::new(0),
			playtest_deferred: RwLock::new(Vec::new()),
		}
	}

	pub fn push<M>(&self, message: M, id: Option<u32>) -> Result<()>
	where
		M: Into<Message>,
	{
		if let Some(id) = id {
			if !self.is_subscribed(id) {
				bail!("Not subscribed")
			}

			let queues = read!(self.queues);
			let sender = queues.get(&id).unwrap().sender.clone();

			sender.send(message.into())?;

			return Ok(());
		}

		let message: Message = message.into();
		let defer_for_playtest = matches!(&message, Message::SyncChanges(_)) && self.is_in_playtest();

		if defer_for_playtest {
			if let Message::SyncChanges(server::SyncChanges(ref changes)) = message {
				write!(self.playtest_deferred).push(changes.clone());
			}
		}

		let mut did_push = defer_for_playtest;
		let mut failed = Vec::new();

		{
			let listeners = read!(self.listeners);
			let queues = read!(self.queues);

			for listener in listeners.iter() {
				// Playtest server/client bridges only handle ExecuteCode routed by role,
				// never regular DataModel SyncChanges.
				if !listener.is_internal && listener.role != "edit" {
					continue;
				}

				// While Studio is in Playtest, defer SyncChanges for Edit listeners until
				// Playtest ends so edits apply cleanly on return to Edit.
				if defer_for_playtest && !listener.is_internal {
					continue;
				}

				if let Some(channel) = queues.get(&listener.id) {
					// Never block the sync loop on a client that stopped reading
					if channel.sender.try_send(message.clone()).is_err() {
						failed.push(listener.id);
					}

					did_push = true;
				}
			}
		}

		for id in failed {
			argon_warn!("Client {id} is not consuming changes, disconnecting it");

			let _ = self.unsubscribe(id);
		}

		if !did_push {
			let max_unsynced_changes = Config::new().max_unsynced_changes;
			let mut unsynced_changes = write!(self.unsynced_changes);

			*unsynced_changes += 1;

			if max_unsynced_changes > 0 && *unsynced_changes >= max_unsynced_changes {
				argon_warn!(
					"There are {} unsynced changes. Connect at least one client to this server or increase max_unsynced_changes setting to suppress this warning",
					unsynced_changes.to_string().bold()
				);
			}
		}

		Ok(())
	}

	/// Sends a message only to non-internal listeners matching `role`
	/// (`"edit"`, `"server"`, or `"client"`). Returns `Ok(true)` if delivered
	/// to at least one matching listener.
	pub fn push_to_role<M>(&self, message: M, role: &str) -> Result<bool>
	where
		M: Into<Message>,
	{
		Ok(self.push_to_role_count(message, role)? > 0)
	}

	/// Sends a message to all non-internal listeners matching `role` and
	/// returns how many listeners received it.
	pub fn push_to_role_count<M>(&self, message: M, role: &str) -> Result<usize>
	where
		M: Into<Message>,
	{
		self.prune();

		let message: Message = message.into();
		let mut delivered = 0usize;
		let mut failed = Vec::new();

		{
			let listeners = read!(self.listeners);
			let queues = read!(self.queues);

			for listener in listeners.iter() {
				if listener.is_internal || listener.role != role {
					continue;
				}

				if let Some(channel) = queues.get(&listener.id) {
					if channel.sender.try_send(message.clone()).is_err() {
						failed.push(listener.id);
					} else {
						delivered += 1;
					}
				}
			}
		}

		for id in failed {
			argon_warn!("Client {id} is not consuming changes, disconnecting it");
			let _ = self.unsubscribe(id);
		}

		Ok(delivered)
	}

	pub fn get(&self, id: u32) -> Result<Option<Message>> {
		if !self.is_subscribed(id) {
			bail!("Not subscribed")
		}

		self.touch(id);

		let queues = read!(self.queues);
		let receiver = queues.get(&id).unwrap().receiver.clone();

		drop(queues);

		let msg = receiver.recv().ok();
		self.touch(id);
		Ok(msg)
	}

	pub fn get_timeout(&self, id: u32) -> Result<Option<Message>> {
		if !self.is_subscribed(id) {
			bail!("Not subscribed")
		}

		self.touch(id);

		let queues = read!(self.queues);
		let receiver = queues.get(&id).unwrap().receiver.clone();

		drop(queues);

		let msg = receiver.recv_timeout(QUEUE_TIMEOUT).ok();
		self.touch(id);
		Ok(msg)
	}

	pub fn get_change(&self, id: u32) -> Result<Message> {
		if !self.is_subscribed(id) {
			bail!("Not subscribed")
		}

		let queues = read!(self.queues);
		let receiver = queues.get(&id).unwrap().receiver.clone();

		drop(queues);

		Ok(loop {
			if let Ok(message) = receiver.recv() {
				if message.is_change() {
					break message;
				}
			}
		})
	}

	pub fn subscribe(&self, id: u32, name: &str) -> Result<()> {
		self.subscribe_with_role(id, name, "edit")
	}

	pub fn subscribe_with_role(&self, id: u32, name: &str, role: &str) -> Result<()> {
		if self.is_subscribed(id) {
			bail!("Already subscribed")
		}

		let is_play_bridge = role == "server" || role == "client";
		if is_play_bridge {
			// Replace any leftover playtest bridge with the same role from a
			// previous run or reconnect so RPC routing always hits the live DM.
			let mut evicted = Vec::new();
			{
				let mut listeners = write!(self.listeners);
				listeners.retain(|l| {
					if !l.is_internal && l.role == role && l.id != id {
						evicted.push(l.id);
						false
					} else {
						true
					}
				});
			}
			if !evicted.is_empty() {
				let mut queues = write!(self.queues);
				for old_id in evicted {
					queues.remove(&old_id);
				}
			}
		}

		let (sender, receiver) = crossbeam_channel::bounded(MAX_QUEUED_MESSAGES);
		let channel = Channel { sender, receiver };

		let listener = Listener {
			id,
			name: name.to_owned(),
			role: role.to_owned(),
			is_internal: false,
			in_playtest: AtomicBool::new(is_play_bridge),
			last_seen: AtomicU64::new(now_ms()),
		};

		write!(self.listeners).push(listener);
		write!(self.queues).insert(id.to_owned(), channel);

		if role == "edit" {
			*write!(self.unsynced_changes) = 0;
			if !self.is_in_playtest() {
				self.flush_playtest_deferred();
			}
		} else if is_play_bridge {
			self.set_all_edit_playtest(true);
		}

		Ok(())
	}

	pub fn subscribe_internal(&self) -> Result<()> {
		let mut id = 0;

		loop {
			if !self.is_subscribed(id) {
				break;
			}

			id += 1;
		}

		let (sender, receiver) = crossbeam_channel::bounded(MAX_QUEUED_MESSAGES);
		let channel = Channel { sender, receiver };

		let listener = Listener {
			id,
			name: format!("Internal listener #{id}"),
			role: String::from("internal"),
			is_internal: true,
			in_playtest: AtomicBool::new(false),
			last_seen: AtomicU64::new(now_ms()),
		};

		write!(self.listeners).push(listener);
		write!(self.queues).insert(id.to_owned(), channel);

		Ok(())
	}

	pub fn unsubscribe(&self, id: u32) -> Result<()> {
		if !self.is_subscribed(id) {
			bail!("Not subscribed")
		}

		let was_play_bridge = {
			let listeners = self.listeners.read().unwrap();
			listeners
				.iter()
				.any(|l| l.id == id && !l.is_internal && (l.role == "server" || l.role == "client"))
		};

		write!(self.listeners).retain(|listener| listener.id != id);
		write!(self.queues).remove(&id);

		if was_play_bridge && !self.has_playtest_bridge_locked() {
			self.set_all_edit_playtest(false);
		}

		Ok(())
	}

	pub fn disconnect(&self, message: &str, id: u32) -> Result<()> {
		if !self.is_subscribed(id) {
			bail!("Not subscribed")
		}

		self.push(
			server::Disconnect {
				message: message.to_owned(),
			},
			Some(id),
		)?;

		Ok(())
	}

	pub fn is_subscribed(&self, id: u32) -> bool {
		read!(self.listeners).iter().any(|listener| listener.id == id)
	}

	pub fn set_playtest(&self, id: u32, in_playtest: bool) {
		let listeners = self.listeners.read().unwrap();
		for listener in listeners.iter() {
			if listener.id == id {
				listener.in_playtest.store(in_playtest, Ordering::Relaxed);
				listener.last_seen.store(now_ms(), Ordering::Relaxed);
			}
		}
		drop(listeners);

		if !in_playtest && !self.has_playtest_bridge_locked() {
			self.flush_playtest_deferred();
		}
	}

	/// Marks all attached `"edit"` listeners as in/out of Playtest and flushes
	/// queued disk edits automatically when returning to Edit mode.
	pub fn set_all_edit_playtest(&self, in_playtest: bool) {
		let now = now_ms();
		{
			let listeners = self.listeners.read().unwrap();
			for listener in listeners.iter() {
				if !listener.is_internal && listener.role == "edit" {
					listener.in_playtest.store(in_playtest, Ordering::Relaxed);
					listener.last_seen.store(now, Ordering::Relaxed);
				}
			}
		}

		if !in_playtest {
			self.flush_playtest_deferred();
		}
	}

	fn has_playtest_bridge_locked(&self) -> bool {
		let listeners = self.listeners.read().unwrap();
		listeners
			.iter()
			.any(|l| !l.is_internal && (l.role == "server" || l.role == "client"))
	}

	/// Returns true when Studio is currently running a Playtest (either a
	/// server/client bridge is attached or an edit listener reported playtest).
	pub fn is_in_playtest(&self) -> bool {
		self.prune();
		let listeners = self.listeners.read().unwrap();
		listeners.iter().any(|l| {
			!l.is_internal
				&& (l.role == "server"
					|| l.role == "client"
					|| (l.role == "edit" && l.in_playtest.load(Ordering::Relaxed)))
		})
	}

	/// Number of individual disk changes currently queued while Studio is in Playtest.
	pub fn pending_playtest_changes(&self) -> usize {
		self.playtest_deferred.read().unwrap().iter().map(Changes::total).sum()
	}

	/// Flushes all disk changes queued during Playtest to connected `"edit"` listeners.
	pub fn flush_playtest_deferred(&self) -> usize {
		let batches: Vec<Changes> = {
			let mut deferred = write!(self.playtest_deferred);
			if deferred.is_empty() {
				return 0;
			}
			std::mem::take(&mut *deferred)
		};

		let mut merged = Changes::new();
		for batch in batches {
			merged.extend(batch);
		}
		let total = merged.total();
		if total == 0 {
			return 0;
		}

		let delivered = self
			.push_to_role(server::SyncChanges(merged.clone()), "edit")
			.unwrap_or(false);
		if !delivered {
			// No edit client ready yet; keep the merged batch queued for when Edit reconnects.
			write!(self.playtest_deferred).push(merged);
			return 0;
		}
		total
	}

	pub fn touch(&self, id: u32) {
		// A read lock is enough: the stamp lives in an atomic, which is what
		// lets a poll refresh it without taking the listeners for writing
		let listeners = self.listeners.read().unwrap();

		for listener in listeners.iter() {
			if listener.id == id {
				listener.last_seen.store(now_ms(), Ordering::Relaxed);
			}
		}
	}

	/// Drops clients that stopped polling. Studio closes without unsubscribing,
	/// and the leftover listener would be counted as a live connection.
	fn prune(&self) {
		let now = now_ms();
		let mut dead = Vec::new();

		let mut dropped_play_bridge = false;

		self.listeners.write().unwrap().retain(|listener| {
			let idle = now.saturating_sub(listener.last_seen.load(Ordering::Relaxed));
			let limit = if listener.role == "server" || listener.role == "client" {
				PLAYTEST_BRIDGE_TIMEOUT_MS
			} else if listener.in_playtest.load(Ordering::Relaxed) {
				PLAYTEST_TIMEOUT_MS
			} else {
				CLIENT_TIMEOUT_MS
			};
			let alive = listener.is_internal || idle <= limit;

			if !alive {
				if !listener.is_internal && (listener.role == "server" || listener.role == "client") {
					dropped_play_bridge = true;
				}
				dead.push(listener.id);
			}

			alive
		});

		if dead.is_empty() {
			return;
		}

		let mut queues = self.queues.write().unwrap();

		for id in dead {
			queues.remove(&id);
		}
		drop(queues);

		if dropped_play_bridge && !self.has_playtest_bridge_locked() {
			self.set_all_edit_playtest(false);
		}
	}

	pub fn get_first_non_internal_listener_name(&self) -> Option<String> {
		read!(self.listeners)
			.iter()
			.find(|listener| !listener.is_internal)
			.map(|listener| listener.name.to_owned())
	}

	pub fn has_client_with_role(&self, role: &str) -> bool {
		self.prune();

		read!(self.listeners)
			.iter()
			.any(|listener| !listener.is_internal && listener.role == role)
	}

	pub fn listener_role(&self, id: u32) -> Option<String> {
		read!(self.listeners)
			.iter()
			.find(|listener| listener.id == id)
			.map(|listener| listener.role.clone())
	}

	pub fn client_roles(&self) -> Vec<(String, String)> {
		self.prune();

		read!(self.listeners)
			.iter()
			.filter(|listener| !listener.is_internal)
			.map(|listener| (listener.name.clone(), listener.role.clone()))
			.collect()
	}

	pub fn unsynced_count(&self) -> usize {
		*self.unsynced_changes.read().unwrap()
	}

	/// Every client currently subscribed, internal listeners excluded. A
	/// session can be healthy with an empty list: the server is up but Studio
	/// is not listening.
	pub fn clients(&self) -> Vec<String> {
		self.prune();

		read!(self.listeners)
			.iter()
			.filter(|listener| !listener.is_internal)
			.map(|listener| listener.name.to_owned())
			.collect()
	}

	/// Returns `(client_id, place_name)` for all live non-internal `"edit"` Studio clients.
	pub fn active_edit_clients(&self) -> Vec<(u32, String)> {
		self.prune();

		read!(self.listeners)
			.iter()
			.filter(|listener| !listener.is_internal && listener.role == "edit")
			.map(|listener| (listener.id, listener.name.to_owned()))
			.collect()
	}

	/// Returns another live `"edit"` client if one (with a different `client_id`)
	/// is already attached to this project.
	pub fn has_other_edit_client(&self, client_id: u32) -> Option<(u32, String)> {
		self.active_edit_clients().into_iter().find(|(id, _)| *id != client_id)
	}

	/// Evicts a stale `"edit"` listener that shares the same Studio place name
	/// and has been idle for at least `min_idle_ms` (e.g. after Studio reload or
	/// Edit <-> Play transition without an explicit `/unsubscribe`), preventing
	/// false 409 Conflict rejections during silent reconnect.
	pub fn evict_stale_same_name_edit(&self, client_id: u32, name: &str, min_idle_ms: u64) -> usize {
		let now = now_ms();
		let mut evicted = Vec::new();
		{
			let mut listeners = self.listeners.write().unwrap();
			listeners.retain(|l| {
				if !l.is_internal
					&& l.role == "edit"
					&& l.id != client_id
					&& l.name.eq_ignore_ascii_case(name)
					&& now.saturating_sub(l.last_seen.load(Ordering::Relaxed)) >= min_idle_ms
				{
					evicted.push(l.id);
					false
				} else {
					true
				}
			});
		}
		if !evicted.is_empty() {
			let mut queues = self.queues.write().unwrap();
			for id in &evicted {
				queues.remove(id);
			}
		}
		evicted.len()
	}
}
