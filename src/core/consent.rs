use serde::{Deserialize, Serialize};
use std::sync::{
	atomic::{AtomicBool, Ordering},
	Mutex,
};

use crate::lock;

/// A confirmation the Studio plugin is waiting on. The interface can always
/// answer it, and so can `polaris consent`, which is what lets an agent clear
/// it without clicking anything
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pending {
	pub client_id: u32,
	/// Short name of the guard that raised the prompt: `project` or `changes`
	pub kind: String,
	pub message: String,
	/// `None` while nobody answered, `accept` or `reject` once someone did
	#[serde(skip_serializing_if = "Option::is_none")]
	pub decision: Option<String>,
}

#[derive(Debug, Default)]
pub struct Consent {
	inner: Mutex<Option<Pending>>,
	auto_accept: AtomicBool,
	/// Explicit opt-in (`--force-initial-push`) required before an initial disk->Studio
	/// overwrite prompt can be auto-accepted. `-y` (`auto_accept`) NEVER sets this.
	allow_initial_push: AtomicBool,
}

impl Consent {
	pub fn new() -> Self {
		Self::default()
	}

	/// When enabled (e.g. via `polaris serve -y`), non-destructive consent prompts
	/// (e.g. `project` confirmation) are accepted automatically, while initial
	/// disk->Studio overwrite prompts (`changes` / `initial_push`) still require
	/// explicit `--force-initial-push`.
	pub fn set_auto_accept(&self, enabled: bool) {
		self.auto_accept.store(enabled, Ordering::Relaxed);
	}

	pub fn is_auto_accept(&self) -> bool {
		self.auto_accept.load(Ordering::Relaxed)
	}

	pub fn set_allow_initial_push(&self, enabled: bool) {
		self.allow_initial_push.store(enabled, Ordering::Relaxed);
	}

	pub fn is_allow_initial_push(&self) -> bool {
		self.allow_initial_push.load(Ordering::Relaxed)
	}

	/// Registers a prompt the plugin is waiting on. The interface shows one at
	/// a time, so a new one replaces whatever was there
	pub fn announce(&self, mut pending: Pending) {
		let is_destructive_initial = pending.kind == "initial_push" || pending.kind == "changes";
		let can_auto = self.auto_accept.load(Ordering::Relaxed)
			&& (!is_destructive_initial || self.allow_initial_push.load(Ordering::Relaxed));
		if can_auto && pending.decision.is_none() {
			pending.decision = Some(String::from("accept"));
		}
		*lock!(self.inner) = Some(pending);
	}

	pub fn get(&self) -> Option<Pending> {
		lock!(self.inner).clone()
	}

	/// Decision waiting for this client. `None` means it is not the one being
	/// asked, so a stale poller cannot answer somebody else's prompt
	pub fn decision_for(&self, client_id: u32) -> Option<String> {
		let inner = lock!(self.inner);
		let pending = inner.as_ref()?;

		if pending.client_id != client_id {
			return None;
		}

		pending.decision.clone()
	}

	pub fn decide(&self, client_id: u32, accept: bool) -> bool {
		let mut inner = lock!(self.inner);

		match inner.as_mut() {
			Some(pending) if pending.client_id == client_id => {
				pending.decision = Some(String::from(if accept { "accept" } else { "reject" }));

				true
			}
			_ => false,
		}
	}

	/// Forgets the prompt once the interface answered it on its own
	pub fn clear(&self, client_id: u32) -> bool {
		let mut inner = lock!(self.inner);

		if inner.as_ref().is_some_and(|pending| pending.client_id == client_id) {
			*inner = None;

			true
		} else {
			false
		}
	}
}
