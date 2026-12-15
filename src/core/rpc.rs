//! Synchronous request/response broker between HTTP endpoints (CLI / MCP)
//! and the long-polling Roblox Studio plugin.

use anyhow::{bail, Result};
use crossbeam_channel::{bounded, Receiver, Sender};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::HashMap, sync::Mutex, time::Duration};
use uuid::Uuid;

use crate::lock;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecLog {
	pub level: String,
	pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MappedStackFrame {
	pub studio_path: String,
	pub disk_path: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub line: Option<usize>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub context: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecResult {
	pub request_id: String,
	pub ok: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub error_code: Option<String>,
	#[serde(default)]
	pub result: Value,
	#[serde(default)]
	pub logs: Vec<ExecLog>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub error: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub traceback: Option<String>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub mapped_stack: Vec<MappedStackFrame>,
	#[serde(default = "default_mode")]
	pub mode: String,
	#[serde(default)]
	pub duration_ms: u64,
}

fn default_mode() -> String {
	String::from("edit")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffEntry {
	pub kind: String,
	pub name: String,
	pub class_name: String,
	pub path: String,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub properties: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffResult {
	pub request_id: String,
	pub ok: bool,
	#[serde(default)]
	pub additions: Vec<DiffEntry>,
	#[serde(default)]
	pub updates: Vec<DiffEntry>,
	#[serde(default)]
	pub removals: Vec<DiffEntry>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InspectFileResult {
	pub request_id: String,
	pub ok: bool,
	pub exists: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub name: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub class_name: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub source: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcPayload {
	pub request_id: String,
	pub ok: bool,
	#[serde(default)]
	pub data: Value,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub error: Option<String>,
}

#[derive(Debug, Default)]
pub struct RpcBroker {
	waiters: Mutex<HashMap<String, Sender<Value>>>,
}

impl RpcBroker {
	pub fn new() -> Self {
		Self::default()
	}

	pub fn register(&self) -> (String, Receiver<Value>) {
		let request_id = Uuid::new_v4().to_string();
		let (tx, rx) = bounded(1);
		lock!(self.waiters).insert(request_id.clone(), tx);
		(request_id, rx)
	}

	pub fn complete(&self, request_id: &str, payload: Value) -> bool {
		let waiter = lock!(self.waiters).remove(request_id);
		if let Some(tx) = waiter {
			let _ = tx.try_send(payload);
			true
		} else {
			false
		}
	}

	pub fn cancel(&self, request_id: &str) {
		lock!(self.waiters).remove(request_id);
	}

	pub fn wait_json(&self, request_id: &str, rx: Receiver<Value>, timeout: Duration) -> Result<Value> {
		match rx.recv_timeout(timeout) {
			Ok(value) => Ok(value),
			Err(_) => {
				self.cancel(request_id);
				bail!(
					"Timed out waiting for Roblox Studio response after {}ms",
					timeout.as_millis()
				)
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;

	#[test]
	fn completes_registered_request() {
		let broker = RpcBroker::new();
		let (id, rx) = broker.register();

		assert!(broker.complete(&id, json!({ "ok": true, "result": 42 })));
		let value = broker.wait_json(&id, rx, Duration::from_secs(1)).unwrap();
		assert_eq!(value["result"], 42);
	}

	#[test]
	fn unknown_request_returns_false() {
		let broker = RpcBroker::new();
		assert!(!broker.complete("missing", json!({})));
	}
}
