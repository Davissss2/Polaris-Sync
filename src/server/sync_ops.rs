//! One-shot synchronization & inspection endpoints for CLI and MCP agents:
//! - `POST /push`: rescan disk, pre-validate Luau, push changes to Studio, await ACK
//! - `POST /pull`: ask Studio plugin for current Studio -> disk changes, apply (or dry-run)
//! - `POST /diff`: ask Studio plugin for live diff without modifying anything
//! - `POST /sync-file`: atomic single-file sync with SHA-256 drift detection
//! - `POST /rpc/result`: generic callback for plugin responses
//! - `POST /heartbeat`: Playtest / Team Create state updates without dropping clients

use actix_msgpack::MsgPack;
use actix_web::{post, web, HttpRequest, HttpResponse};
use log::trace;
use rbx_dom_weak::{
	types::{Ref, Variant},
	ustr, AHashMap, Instance, InstanceBuilder, WeakDom,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
	fs::{self, File},
	io::BufWriter,
	path::{Path, PathBuf},
	sync::Arc,
	time::Duration,
};

use crate::{
	core::{
		baseline::{self, DiffScriptChange, DriftedScript},
		changes::Changes,
		hash,
		meta::Meta,
		processor::read,
		rpc::InspectFileResult,
		snapshot::{AddedSnapshot, Snapshot, UpdatedSnapshot},
	},
	luau_check::{self, SyntaxIssue},
	server::{
		self, AabbOverlapRequest, ApplyLightingRequest, Auth, CompileCheckRequest, DiagnoseRequest, DiffRequest,
		ExecuteCode, GetLogsRequest, InspectFileRequest, InspectInstanceRequest, InstallMeshRequest,
		PullInstanceRequest, PullRequest, PushInstanceRequest, RaycastAuditRequest, ResolveAssetsRequest, Router,
		SavePlaceRequest, SearchRequest, SetPropsRequest, SmokeProbeRequest, SyncAckRequest, SyncChanges,
		TerrainSplineRequest, TreeRequest, VerifySyncRequest,
	},
	util,
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PushBody {
	#[serde(default)]
	scripts_only: Option<bool>,
	#[serde(default = "default_true")]
	validate: bool,
	#[serde(default)]
	dry_run: bool,
	#[serde(default)]
	force_full: bool,
	#[serde(default = "default_true")]
	fail_on_remote_drift: bool,
	#[serde(default)]
	force_overwrite: bool,
	#[serde(default = "default_push_mode")]
	mode: String,
	#[serde(default = "default_verify_scope")]
	verify_scope: String,
	#[serde(default = "default_timeout_ms")]
	timeout_ms: u64,
}

fn default_push_mode() -> String {
	String::from("edit")
}

fn default_verify_scope() -> String {
	String::from("auto")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompileError {
	pub file: String,
	pub line: usize,
	pub msg: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MismatchedScript {
	pub file: String,
	pub path: String,
	pub reason: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub disk_hash: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub studio_hash: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PushResponse {
	ok: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	error_code: Option<String>,
	mode: String,
	dry_run: bool,
	studio_connected: bool,
	acknowledged: bool,
	in_sync: bool,
	checked_scripts: usize,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	mismatched: Vec<MismatchedScript>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	drifted_scripts: Vec<DriftedScript>,
	#[serde(skip_serializing_if = "Option::is_none")]
	place_id: Option<u64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	universe_id: Option<u64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	project_name: Option<String>,
	scripts_only: bool,
	additions: usize,
	updates: usize,
	removals: usize,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	validation_errors: Vec<SyntaxIssue>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	compile_errors: Vec<CompileError>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	recent_errors: Vec<Value>,
	#[serde(skip_serializing_if = "Option::is_none")]
	error: Option<String>,
}

fn default_true() -> bool {
	true
}

fn default_timeout_ms() -> u64 {
	15_000
}

fn parse_compile_errors(val: &Value) -> Vec<CompileError> {
	val.get("compileErrors")
		.and_then(|v| serde_json::from_value::<Vec<CompileError>>(v.clone()).ok())
		.unwrap_or_default()
}

fn parse_mismatched(val: &Value) -> Vec<MismatchedScript> {
	val.get("mismatched")
		.and_then(|v| serde_json::from_value::<Vec<MismatchedScript>>(v.clone()).ok())
		.unwrap_or_default()
}

fn is_studio_assistant_or_plugin_error(entry: &Value) -> bool {
	let msg = entry.get("msg").and_then(Value::as_str).unwrap_or("");
	let stack = entry.get("stack").and_then(Value::as_str).unwrap_or("");
	for text in [msg, stack] {
		if text.contains("AssistantCommand")
			|| text.contains("user_Polaris")
			|| text.contains("[Polaris]")
			|| text.contains("Polaris.Log")
			|| text.contains("Polaris.Executor")
			|| text.contains("cloud_")
		{
			return true;
		}
	}
	false
}

fn filter_push_recent_errors(entries: Vec<Value>, since_ts: Option<u64>) -> Vec<Value> {
	entries
		.into_iter()
		.filter(|entry| {
			if is_studio_assistant_or_plugin_error(entry) {
				return false;
			}
			if let Some(min_ts) = since_ts {
				let entry_ts = entry
					.get("lastTs")
					.or_else(|| entry.get("ts"))
					.and_then(Value::as_u64)
					.unwrap_or(0);
				if entry_ts > 0 && entry_ts < min_ts {
					return false;
				}
			}
			true
		})
		.collect()
}

fn parse_recent_errors(val: &Value, since_ts: Option<u64>) -> Vec<Value> {
	let raw = val
		.get("recentErrors")
		.and_then(Value::as_array)
		.cloned()
		.unwrap_or_default();
	filter_push_recent_errors(raw, since_ts)
}

fn now_unix_secs() -> u64 {
	std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.unwrap_or_default()
		.as_secs()
}

fn snapshot_contains_id(snap: &crate::core::snapshot::AddedSnapshot, target: rbx_dom_weak::types::Ref) -> bool {
	fn walk_children(children: &[crate::core::snapshot::Snapshot], target: rbx_dom_weak::types::Ref) -> bool {
		for child in children {
			if child.id == target || walk_children(&child.children, target) {
				return true;
			}
		}
		false
	}
	snap.id == target || walk_children(&snap.children, target)
}

/// Evaluates live Studio `VerifySyncRequest` results against `.polaris/sync-baseline.json`.
/// Always FAILS CLOSED on unreadable Studio sources or malformed replies so stale local
/// scripts can never overwrite newer remote Studio work.
fn evaluate_script_drift_against_baseline(
	present_entries: &[crate::server::VerifySyncEntry],
	removed_entries: &[crate::server::VerifySyncEntry],
	mismatched: &[MismatchedScript],
	baseline_opt: Option<&baseline::SyncBaseline>,
) -> Vec<DriftedScript> {
	let mut drifted_scripts: Vec<DriftedScript> = Vec::new();

	for entry in present_entries {
		let found = mismatched.iter().find(|m| {
			baseline::normalize_instance_path(&m.path) == baseline::normalize_instance_path(&entry.path)
				|| baseline::normalize_script_path(&m.file) == baseline::normalize_script_path(&entry.file)
		});
		let base_sha = baseline_opt.and_then(|b| b.get_sha_by_file_or_instance(Some(&entry.file), &entry.path));

		let studio_sha: Option<&str> = match found {
			None => Some(entry.disk_hash.as_str()),
			Some(m) => match m.reason.as_str() {
				"duplicate_sibling" => Some(entry.disk_hash.as_str()),
				"missing_in_studio" => None,
				"hash_mismatch" => {
					if let Some(sh) = m.studio_hash.as_deref() {
						Some(sh)
					} else {
						drifted_scripts.push(DriftedScript {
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
					drifted_scripts.push(DriftedScript {
						file: baseline::normalize_script_path(&entry.file),
						instance_path: baseline::normalize_instance_path(&entry.path),
						reason: format!("studio_unverifiable:{other}"),
						studio_sha: m.studio_hash.clone(),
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
			drifted_scripts.push(d);
		}
	}

	for entry in removed_entries {
		let found = mismatched.iter().find(|m| {
			baseline::normalize_instance_path(&m.path) == baseline::normalize_instance_path(&entry.path)
				|| baseline::normalize_script_path(&m.file) == baseline::normalize_script_path(&entry.file)
		});
		let base_sha = baseline_opt.and_then(|b| b.get_sha_by_file_or_instance(Some(&entry.file), &entry.path));

		match found {
			Some(m) if m.reason == "missing_in_studio" => {}
			Some(m) if m.reason == "hash_mismatch" => {
				if let Some(sh) = m.studio_hash.as_deref() {
					if let Some(d) =
						baseline::check_script_drift(&entry.file, &entry.path, None, Some(sh), base_sha)
					{
						drifted_scripts.push(d);
					}
				} else {
					drifted_scripts.push(DriftedScript {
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
				drifted_scripts.push(DriftedScript {
					file: baseline::normalize_script_path(&entry.file),
					instance_path: baseline::normalize_instance_path(&entry.path),
					reason: format!("studio_unverifiable:{}", m.reason),
					studio_sha: m.studio_hash.clone(),
					disk_sha: None,
					baseline_sha: base_sha.map(str::to_owned),
				});
			}
			None => {
				drifted_scripts.push(DriftedScript {
					file: baseline::normalize_script_path(&entry.file),
					instance_path: baseline::normalize_instance_path(&entry.path),
					reason: String::from("studio_unverifiable:missing_reply"),
					studio_sha: None,
					disk_sha: None,
					baseline_sha: base_sha.map(str::to_owned),
				});
			}
		}
	}

	drifted_scripts.sort_by(|a, b| a.file.cmp(&b.file).then_with(|| a.instance_path.cmp(&b.instance_path)));
	drifted_scripts
}

#[post("/push")]
pub async fn push(
	http_request: HttpRequest,
	body: web::Json<PushBody>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	trace!("Received request: push");

	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let mode = match body.mode.as_str() {
		"edit" | "server" | "client" => body.mode.clone(),
		other => {
			return HttpResponse::BadRequest().json(PushResponse {
				ok: false,
				error_code: Some(String::from("INVALID_MODE")),
				mode: other.to_owned(),
				dry_run: body.dry_run,
				studio_connected: false,
				acknowledged: false,
				in_sync: false,
				checked_scripts: 0,
				mismatched: Vec::new(),
				drifted_scripts: Vec::new(),
				place_id: None,
				universe_id: None,
				project_name: None,
				scripts_only: body.scripts_only.unwrap_or(false),
				additions: 0,
				updates: 0,
				removals: 0,
				validation_errors: Vec::new(),
				compile_errors: Vec::new(),
				recent_errors: Vec::new(),
				error: Some(format!(
					"Invalid push mode '{other}'. Expected one of: edit, server, client"
				)),
			});
		}
	};

	let core = match router.resolve_for_project_sync(&http_request, body.scripts_only, !body.dry_run) {
		Ok(core) => core,
		Err((status, code, err)) => {
			return HttpResponse::build(status).json(PushResponse {
				ok: false,
				error_code: Some(code.to_owned()),
				mode,
				dry_run: body.dry_run,
				studio_connected: false,
				acknowledged: false,
				in_sync: false,
				checked_scripts: 0,
				mismatched: Vec::new(),
				drifted_scripts: Vec::new(),
				place_id: None,
				universe_id: None,
				project_name: None,
				scripts_only: body.scripts_only.unwrap_or(false),
				additions: 0,
				updates: 0,
				removals: 0,
				validation_errors: Vec::new(),
				compile_errors: Vec::new(),
				recent_errors: Vec::new(),
				error: Some(err),
			});
		}
	};

	let studio_connected = core.queue().has_client_with_role("edit");
	let place_id = core.place();
	let universe_id = core.game_id();
	let project_name = Some(core.name());
	let effective_scripts_only = body.scripts_only.unwrap_or_else(|| core.scripts_only());

	if core.live_only() {
		return HttpResponse::BadRequest().json(PushResponse {
			ok: false,
			error_code: Some(String::from("LIVE_ONLY_MODE")),
			mode,
			dry_run: body.dry_run,
			studio_connected,
			acknowledged: false,
			in_sync: false,
			checked_scripts: 0,
			mismatched: Vec::new(),
			drifted_scripts: Vec::new(),
			place_id,
			universe_id,
			project_name,
			scripts_only: effective_scripts_only,
			additions: 0,
			updates: 0,
			removals: 0,
			validation_errors: Vec::new(),
			compile_errors: Vec::new(),
			recent_errors: Vec::new(),
			error: Some(String::from(
				"Session is running in live-only mode (no local project on disk). Pass a project path or use polaris_switch_project to push files.",
			)),
		});
	}

	// Explicit Edit vs Play guard: refuse mutating Studio DataModel while in Playtest
	if !body.dry_run && (mode != "edit" || core.is_in_play_mode()) {
		let msg = if mode != "edit" {
			format!(
				"Cannot push architecture/script changes in '{mode}' mode. Pushing requires Studio Edit mode (mode='edit')."
			)
		} else {
			String::from(
				"Studio is currently in Playtest mode. Pushing edits during Playtest is blocked to protect the place; stop Playtest first (disk changes remain queued and apply automatically on return to Edit).",
			)
		};
		return HttpResponse::Conflict().json(PushResponse {
			ok: false,
			error_code: Some(String::from("IN_PLAY_MODE")),
			mode,
			dry_run: false,
			studio_connected,
			acknowledged: false,
			in_sync: false,
			checked_scripts: 0,
			mismatched: Vec::new(),
			drifted_scripts: Vec::new(),
			place_id,
			universe_id,
			project_name,
			scripts_only: effective_scripts_only,
			additions: 0,
			updates: 0,
			removals: 0,
			validation_errors: Vec::new(),
			compile_errors: Vec::new(),
			recent_errors: Vec::new(),
			error: Some(msg),
		});
	}

	// Hard anti-cross-push lock: block pushing to published places not bound in default.project.json
	if !body.dry_run {
		if let Err((code, reason)) = core.check_write_place_binding() {
			return HttpResponse::Conflict().json(PushResponse {
				ok: false,
				error_code: Some(String::from(code)),
				mode,
				dry_run: false,
				studio_connected,
				acknowledged: false,
				in_sync: false,
				checked_scripts: 0,
				mismatched: Vec::new(),
				drifted_scripts: Vec::new(),
				place_id,
				universe_id,
				project_name,
				scripts_only: effective_scripts_only,
				additions: 0,
				updates: 0,
				removals: 0,
				validation_errors: Vec::new(),
				compile_errors: Vec::new(),
				recent_errors: Vec::new(),
				error: Some(reason),
			});
		}
	}

	let pre_scripts = core.collect_script_entries_by_ref();

	let (changes, issues) = match core.rescan_disk(body.scripts_only, body.validate) {
		Ok(res) => res,
		Err(err) => {
			return HttpResponse::InternalServerError().json(PushResponse {
				ok: false,
				error_code: None,
				mode,
				dry_run: body.dry_run,
				studio_connected,
				acknowledged: false,
				in_sync: false,
				checked_scripts: 0,
				mismatched: Vec::new(),
				drifted_scripts: Vec::new(),
				place_id,
				universe_id,
				project_name,
				scripts_only: effective_scripts_only,
				additions: 0,
				updates: 0,
				removals: 0,
				validation_errors: Vec::new(),
				compile_errors: Vec::new(),
				recent_errors: Vec::new(),
				error: Some(err.to_string()),
			});
		}
	};

	if !issues.is_empty() {
		let compile_errors: Vec<CompileError> = issues
			.iter()
			.map(|i| CompileError {
				file: i.file.clone().unwrap_or_else(|| String::from("<script>")),
				line: i.line,
				msg: i.message.clone(),
			})
			.collect();
		return HttpResponse::BadRequest().json(PushResponse {
			ok: false,
			error_code: Some(String::from("LUAU_SYNTAX_ERROR")),
			mode,
			dry_run: body.dry_run,
			studio_connected,
			acknowledged: false,
			in_sync: false,
			checked_scripts: 0,
			mismatched: Vec::new(),
			drifted_scripts: Vec::new(),
			place_id,
			universe_id,
			project_name,
			scripts_only: effective_scripts_only,
			additions: changes.additions.len(),
			updates: changes.updates.len(),
			removals: changes.removals.len(),
			validation_errors: issues,
			compile_errors,
			recent_errors: Vec::new(),
			error: Some(String::from("Luau syntax validation failed; push aborted")),
		});
	}

	let additions = changes.additions.len();
	let mut updates = changes.updates.len();
	let removals = changes.removals.len();
	let timeout = Duration::from_millis(body.timeout_ms.clamp(500, 120_000));

	if !studio_connected {
		if body.dry_run {
			return HttpResponse::Ok().json(PushResponse {
				ok: true,
				error_code: None,
				mode,
				dry_run: true,
				studio_connected: false,
				acknowledged: false,
				in_sync: false,
				checked_scripts: 0,
				mismatched: Vec::new(),
				drifted_scripts: Vec::new(),
				place_id,
				universe_id,
				project_name,
				scripts_only: effective_scripts_only,
				additions,
				updates,
				removals,
				validation_errors: Vec::new(),
				compile_errors: Vec::new(),
				recent_errors: Vec::new(),
				error: None,
			});
		}

		return HttpResponse::ServiceUnavailable().json(PushResponse {
			ok: false,
			error_code: Some(String::from("STUDIO_NOT_CONNECTED")),
			mode,
			dry_run: false,
			studio_connected: false,
			acknowledged: false,
			in_sync: false,
			checked_scripts: 0,
			mismatched: Vec::new(),
			drifted_scripts: Vec::new(),
			place_id,
			universe_id,
			project_name,
			scripts_only: effective_scripts_only,
			additions,
			updates,
			removals,
			validation_errors: Vec::new(),
			compile_errors: Vec::new(),
			recent_errors: Vec::new(),
			error: Some(String::from(
				"No Studio editor connected. Open Studio and connect Polaris (or enable AutoConnect).",
			)),
		});
	}

	// Remote Studio drift guard (default ON; opt-out with `--force-overwrite` or `failOnRemoteDrift=false`):
	// Compare live Studio SHA-256 against `.polaris/sync-baseline.json` BEFORE mutating Studio.
	let enforce_drift_guard = body.fail_on_remote_drift && !body.force_overwrite;
	let all_scripts = core.collect_script_hashes();
	let removed_scripts: Vec<crate::server::VerifySyncEntry> = changes
		.removals
		.iter()
		.filter_map(|id| pre_scripts.get(id).cloned())
		.map(|mut entry| {
			entry.disk_hash = String::new();
			entry
		})
		.collect();

	let run_verify = |entries: Vec<crate::server::VerifySyncEntry>, validate: bool| {
		let core = core.clone();
		async move {
			let (req_id, rx) = core.rpc().register();
			let _ = core.queue().push_to_role(
				VerifySyncRequest {
					request_id: req_id.clone(),
					scripts: entries,
					validate,
				},
				"edit",
			);
			let rpc = core.rpc();
			let id_clone = req_id.clone();
			web::block(move || rpc.wait_json(&id_clone, rx, timeout))
				.await
				.ok()
				.and_then(Result::ok)
		}
	};

	let mut pre_verify_mismatched: Option<Vec<MismatchedScript>> = None;
	if enforce_drift_guard && (!all_scripts.is_empty() || !removed_scripts.is_empty()) {
		let mut check_entries = all_scripts.clone();
		check_entries.extend(removed_scripts.clone());
		let checked_count = check_entries.len();

		let Some(ref pre_val) = run_verify(check_entries, false).await else {
			return HttpResponse::ServiceUnavailable().json(PushResponse {
				ok: false,
				error_code: Some(String::from("REMOTE_DRIFT_CHECK_FAILED")),
				mode,
				dry_run: body.dry_run,
				studio_connected: true,
				acknowledged: false,
				in_sync: false,
				checked_scripts: checked_count,
				mismatched: Vec::new(),
				drifted_scripts: Vec::new(),
				place_id,
				universe_id,
				project_name,
				scripts_only: effective_scripts_only,
				additions,
				updates,
				removals,
				validation_errors: Vec::new(),
				compile_errors: Vec::new(),
				recent_errors: Vec::new(),
				error: Some(String::from(
					"Could not verify live Studio SHA-256 before push (Studio did not reply within timeout); push aborted without mutating Studio to prevent overwrites. Retry, update the Polaris Studio plugin, or pass `--force-overwrite`.",
				)),
			});
		};

		let pre_mism = parse_mismatched(pre_val);
		let baseline_opt = core.load_baseline();
		let drifted_scripts = evaluate_script_drift_against_baseline(
			&all_scripts,
			&removed_scripts,
			&pre_mism,
			baseline_opt.as_ref(),
		);

		if !drifted_scripts.is_empty() {
			let count = drifted_scripts.len();
			return HttpResponse::Conflict().json(PushResponse {
				ok: false,
				error_code: Some(String::from("REMOTE_STUDIO_DRIFT")),
				mode,
				dry_run: body.dry_run,
				studio_connected: true,
				acknowledged: true,
				in_sync: false,
				checked_scripts: checked_count,
				mismatched: pre_mism,
				drifted_scripts,
				place_id,
				universe_id,
				project_name,
				scripts_only: effective_scripts_only,
				additions,
				updates,
				removals,
				validation_errors: Vec::new(),
				compile_errors: Vec::new(),
				recent_errors: Vec::new(),
				error: Some(format!(
					"Remote Studio drift detected on {count} script(s); push aborted without mutating Studio. Run `polaris pull` first or pass `--force-overwrite`."
				)),
			});
		}

		pre_verify_mismatched = Some(pre_mism);
	}

	// Pre-push real Studio `loadstring` compile check on incoming changes before touching DataModel
	let mut precompiled_changed = false;
	if body.validate && !changes.is_empty() {
		let scripts = core.collect_changes_scripts(&changes);
		if !scripts.is_empty() {
			let (req_id, rx) = core.rpc().register();
			let _ = core.queue().push_to_role(
				CompileCheckRequest {
					request_id: req_id.clone(),
					scripts,
				},
				"edit",
			);
			let rpc = core.rpc();
			let id_clone = req_id.clone();
			if let Ok(Ok(val)) = web::block(move || rpc.wait_json(&id_clone, rx, timeout)).await {
				let compile_errors = parse_compile_errors(&val);
				if !compile_errors.is_empty() {
					return HttpResponse::BadRequest().json(PushResponse {
						ok: false,
						error_code: Some(String::from("LUAU_COMPILE_ERROR")),
						mode,
						dry_run: body.dry_run,
						studio_connected: true,
						acknowledged: true,
						in_sync: false,
						checked_scripts: 0,
						mismatched: Vec::new(),
						drifted_scripts: Vec::new(),
						place_id,
						universe_id,
						project_name,
						scripts_only: effective_scripts_only,
						additions,
						updates,
						removals,
						validation_errors: Vec::new(),
						compile_errors,
						recent_errors: Vec::new(),
						error: Some(String::from(
							"Luau compilation failed in Studio (loadstring); push aborted",
						)),
					});
				}
				precompiled_changed = true;
			}
		}
	}

	let mut additions = additions;
	let had_changes = !changes.is_empty();
	let changed_entries = if had_changes {
		core.collect_changes_script_hashes(&changes)
	} else {
		Vec::new()
	};

	if !body.dry_run && had_changes {
		if let Err(err) = core.queue().push_to_role(SyncChanges(changes), "edit") {
			return HttpResponse::InternalServerError().json(PushResponse {
				ok: false,
				error_code: None,
				mode,
				dry_run: false,
				studio_connected: true,
				acknowledged: false,
				in_sync: false,
				checked_scripts: 0,
				mismatched: Vec::new(),
				drifted_scripts: Vec::new(),
				place_id,
				universe_id,
				project_name,
				scripts_only: effective_scripts_only,
				additions,
				updates,
				removals,
				validation_errors: Vec::new(),
				compile_errors: Vec::new(),
				recent_errors: Vec::new(),
				error: Some(err.to_string()),
			});
		}
	}

	// Scope SHA-256 verification cleanly:
	// - "none": fast ACK only (unless pre-check or force_overwrite needs reconcile)
	// - "changed": verify only scripts touched in this push
	// - "all" (or force_full / force_overwrite): verify every tracked script in the project
	// - "auto" (default): verify changed scripts when delta exists, else verify all (cached in Studio)
	let scope = if body.force_full || body.force_overwrite {
		"all"
	} else if !had_changes && pre_verify_mismatched.as_ref().is_some_and(|m| !m.is_empty()) {
		"all"
	} else {
		body.verify_scope.as_str()
	};

	let script_entries = match scope {
		"none" => Vec::new(),
		"changed" => changed_entries.clone(),
		"all" => all_scripts.clone(),
		_ => {
			if had_changes {
				changed_entries.clone()
			} else {
				all_scripts.clone()
			}
		}
	};
	let expected_checked = script_entries.len();
	// Avoid double `loadstring` when we just pre-compiled all changed scripts above
	let verify_validate = body.validate && !(precompiled_changed && scope != "all");

	let push_since_ts = Some(now_unix_secs().saturating_sub(2));
	let verify_reply = if script_entries.is_empty() {
		None
	} else {
		run_verify(script_entries.clone(), verify_validate).await
	};

	let (mut acked, mut in_sync, mut checked_scripts, mut mismatched, mut compile_errors, mut recent_errors) =
		if let Some(ref val) = verify_reply {
			let mismatched = parse_mismatched(val);
			let compile_errors = parse_compile_errors(val);
			let recent = parse_recent_errors(val, push_since_ts);
			let checked = val
				.get("checkedScripts")
				.and_then(Value::as_u64)
				.map(|n| n as usize)
				.unwrap_or(expected_checked);
			let synced = val
				.get("inSync")
				.and_then(Value::as_bool)
				.unwrap_or(mismatched.is_empty());
			(true, synced, checked, mismatched, compile_errors, recent)
		} else {
			// Lightweight SyncAckRequest (used for verifyScope="none", non-script pushes, or older plugins)
			let (request_id, rx) = core.rpc().register();
			let _ = core.queue().push_to_role(
				SyncAckRequest {
					request_id: request_id.clone(),
				},
				"edit",
			);
			let rpc = core.rpc();
			let id_clone = request_id.clone();
			let ack_reply = web::block(move || rpc.wait_json(&id_clone, rx, timeout))
				.await
				.ok()
				.and_then(Result::ok);
			let recent = ack_reply
				.as_ref()
				.map(|v| parse_recent_errors(v, push_since_ts))
				.unwrap_or_default();
			let fallback_ack = ack_reply.is_some();
			(fallback_ack, fallback_ack, 0, Vec::new(), Vec::new(), recent)
		};

	// Auto-reconcile any SHA-256 drifted scripts in Studio when not dry-run.
	// When `force_full` is set and the connected plugin is older (no VerifySyncRequest reply),
	// ONLY push unconditionally if remote drift protection was explicitly disabled.
	let force_push_all = body.force_full && verify_reply.is_none() && !enforce_drift_guard;
	if !body.dry_run && ((!mismatched.is_empty() && compile_errors.is_empty()) || force_push_all) {
		if enforce_drift_guard && !mismatched.is_empty() {
			let baseline_opt = core.load_baseline();
			let drifted_scripts = evaluate_script_drift_against_baseline(
				&script_entries,
				&[],
				&mismatched,
				baseline_opt.as_ref(),
			);
			if !drifted_scripts.is_empty() {
				let count = drifted_scripts.len();
				return HttpResponse::Conflict().json(PushResponse {
					ok: false,
					error_code: Some(String::from("REMOTE_STUDIO_DRIFT")),
					mode,
					dry_run: false,
					studio_connected: true,
					acknowledged: acked,
					in_sync: false,
					checked_scripts,
					mismatched,
					drifted_scripts,
					place_id,
					universe_id,
					project_name,
					scripts_only: effective_scripts_only,
					additions,
					updates,
					removals,
					validation_errors: Vec::new(),
					compile_errors: Vec::new(),
					recent_errors,
					error: Some(format!(
						"Remote Studio drift detected on {count} script(s) before reconcile; reconcile aborted to protect Studio. Run `polaris pull` first or pass `--force-overwrite`."
					)),
				});
			}
		}

		let (update_refs, add_refs): (Vec<rbx_dom_weak::types::Ref>, Vec<rbx_dom_weak::types::Ref>) = if force_push_all
		{
			(script_entries.iter().map(|entry| entry.id).collect(), Vec::new())
		} else {
			let mut upd = Vec::new();
			let mut add = Vec::new();
			for entry in &script_entries {
				if let Some(m) = mismatched.iter().find(|m| m.path == entry.path || m.file == entry.file) {
					if m.reason == "missing_in_studio" {
						add.push(entry.id);
					} else {
						upd.push(entry.id);
					}
				}
			}
			(upd, add)
		};

		let reconcile = core.build_script_reconcile_changes_detailed(&update_refs, &add_refs);
		if !reconcile.is_empty() {
			let mut compile_blocked = false;
			if body.validate {
				let reconcile_scripts = core.collect_changes_scripts(&reconcile);
				if !reconcile_scripts.is_empty() {
					let (req_id, rx) = core.rpc().register();
					let _ = core.queue().push_to_role(
						CompileCheckRequest {
							request_id: req_id.clone(),
							scripts: reconcile_scripts,
						},
						"edit",
					);
					let rpc = core.rpc();
					let id_clone = req_id.clone();
					if let Ok(Ok(val)) = web::block(move || rpc.wait_json(&id_clone, rx, timeout)).await {
						let errs = parse_compile_errors(&val);
						if !errs.is_empty() {
							compile_errors = errs;
							compile_blocked = true;
						}
					}
				}
			}

			if !compile_blocked {
				let reconciled_adds = reconcile.additions.len();
				let reconciled_updates = reconcile.updates.len();
				if core.queue().push_to_role(SyncChanges(reconcile), "edit").is_ok() {
					additions += reconciled_adds;
					updates += reconciled_updates;
					if let Some(ref val) = run_verify(script_entries.clone(), body.validate).await {
						mismatched = parse_mismatched(val);
						compile_errors = parse_compile_errors(val);
						let latest_errs = parse_recent_errors(val, push_since_ts);
						if !latest_errs.is_empty() {
							recent_errors = latest_errs;
						}
						checked_scripts = val
							.get("checkedScripts")
							.and_then(Value::as_u64)
							.map(|n| n as usize)
							.unwrap_or(expected_checked);
						in_sync = val
							.get("inSync")
							.and_then(Value::as_bool)
							.unwrap_or(mismatched.is_empty());
						acked = true;
					}
				}
			}
		}
	}

	if body.validate && !compile_errors.is_empty() {
		return HttpResponse::BadRequest().json(PushResponse {
			ok: false,
			error_code: Some(String::from("LUAU_COMPILE_ERROR")),
			mode,
			dry_run: body.dry_run,
			studio_connected: true,
			acknowledged: acked,
			in_sync,
			checked_scripts,
			mismatched,
			drifted_scripts: Vec::new(),
			place_id,
			universe_id,
			project_name,
			scripts_only: effective_scripts_only,
			additions,
			updates,
			removals,
			validation_errors: Vec::new(),
			compile_errors,
			recent_errors,
			error: Some(String::from("Luau compilation failed in Studio (loadstring)")),
		});
	}

	// Persist verified script SHA-256 baseline after successful non-dry-run push
	if !body.dry_run && acked {
		let full_project_verified =
			mismatched.is_empty() && (scope == "all" || enforce_drift_guard || body.force_overwrite || !had_changes);
		if full_project_verified {
			let _ = core.record_baseline_from_tree("push");
		} else {
			let mismatched_files: std::collections::HashSet<String> = mismatched
				.iter()
				.map(|m| baseline::normalize_script_path(&m.file))
				.collect();
			let upserts: Vec<(String, Option<String>, String)> = changed_entries
				.iter()
				.chain(script_entries.iter())
				.filter(|e| !mismatched_files.contains(&baseline::normalize_script_path(&e.file)))
				.map(|e| (e.file.clone(), Some(e.path.clone()), e.disk_hash.clone()))
				.collect();
			let removed_files: Vec<String> = removed_scripts.iter().map(|e| e.file.clone()).collect();
			let _ = core.update_baseline_entries("push", &upserts, &removed_files);
		}
	}

	HttpResponse::Ok().json(PushResponse {
		ok: true,
		error_code: None,
		mode,
		dry_run: body.dry_run,
		studio_connected: true,
		acknowledged: acked,
		in_sync,
		checked_scripts,
		mismatched,
		drifted_scripts: Vec::new(),
		place_id,
		universe_id,
		project_name,
		scripts_only: effective_scripts_only,
		additions,
		updates,
		removals,
		validation_errors: Vec::new(),
		compile_errors: Vec::new(),
		recent_errors,
		error: None,
	})
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DiffBody {
	#[serde(default)]
	scripts_only: Option<bool>,
	#[serde(default = "default_true")]
	include_visual: bool,
	#[serde(default = "default_timeout_ms")]
	timeout_ms: u64,
}

fn diff_object_maps(
	category: &str,
	path: &str,
	prev_obj: &serde_json::Map<String, Value>,
	curr_obj: &serde_json::Map<String, Value>,
	drift: &mut Vec<Value>,
) {
	let mut keys: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
	for k in prev_obj.keys().chain(curr_obj.keys()) {
		if k != "path" && k != "name" && k != "className" {
			keys.insert(k.as_str());
		}
	}
	for k in keys {
		let before = prev_obj.get(k);
		let after = curr_obj.get(k);
		if before != after {
			drift.push(serde_json::json!({
				"category": category,
				"path": path,
				"property": k,
				"before": before.cloned().unwrap_or(Value::Null),
				"after": after.cloned().unwrap_or(Value::Null),
			}));
		}
	}
}

fn index_by_path(arr: Option<&Vec<Value>>) -> std::collections::BTreeMap<String, &serde_json::Map<String, Value>> {
	let mut m = std::collections::BTreeMap::new();
	if let Some(items) = arr {
		for item in items {
			if let Some(obj) = item.as_object() {
				if let Some(p) = obj.get("path").and_then(Value::as_str) {
					m.insert(p.to_owned(), obj);
				}
			}
		}
	}
	m
}

fn diff_keyed_arrays(
	category: &str,
	prev_arr: Option<&Vec<Value>>,
	curr_arr: Option<&Vec<Value>>,
	drift: &mut Vec<Value>,
) {
	let prev_map = index_by_path(prev_arr);
	let curr_map = index_by_path(curr_arr);

	for (path, curr_obj) in &curr_map {
		if let Some(prev_obj) = prev_map.get(path) {
			diff_object_maps(category, path, prev_obj, curr_obj, drift);
		} else {
			drift.push(serde_json::json!({
				"category": category,
				"path": path,
				"property": "<added>",
				"before": Value::Null,
				"after": Value::Object((*curr_obj).clone()),
			}));
		}
	}
	for path in prev_map.keys() {
		if !curr_map.contains_key(path) {
			drift.push(serde_json::json!({
				"category": category,
				"path": path,
				"property": "<removed>",
				"before": true,
				"after": Value::Null,
			}));
		}
	}
}

pub fn compute_visual_drift_and_summary(prev: Option<&Value>, curr: &Value) -> (Vec<Value>, Value) {
	let mut drift: Vec<Value> = Vec::new();
	if let Some(prev_val) = prev {
		if let (Some(p_light), Some(c_light)) = (
			prev_val.get("lighting").and_then(Value::as_object),
			curr.get("lighting").and_then(Value::as_object),
		) {
			diff_object_maps("lighting", "Lighting", p_light, c_light, &mut drift);
		}
		diff_keyed_arrays(
			"lighting",
			prev_val.get("lightingChildren").and_then(Value::as_array),
			curr.get("lightingChildren").and_then(Value::as_array),
			&mut drift,
		);
		diff_keyed_arrays(
			"ui",
			prev_val.get("screenGuis").and_then(Value::as_array),
			curr.get("screenGuis").and_then(Value::as_array),
			&mut drift,
		);
		diff_keyed_arrays(
			"surfaceAppearance",
			prev_val.get("surfaceAppearances").and_then(Value::as_array),
			curr.get("surfaceAppearances").and_then(Value::as_array),
			&mut drift,
		);
	}

	let summary = serde_json::json!({
		"hasPreviousBaseline": prev.is_some(),
		"driftCount": drift.len(),
		"lighting": curr.get("lighting").cloned().unwrap_or(Value::Null),
		"lightingChildren": curr.get("lightingChildren").cloned().unwrap_or_else(|| serde_json::json!([])),
		"screenGuis": curr.get("screenGuis").cloned().unwrap_or_else(|| serde_json::json!([])),
		"displayOrderCollisions": curr.get("displayOrderCollisions").cloned().unwrap_or_else(|| serde_json::json!([])),
		"surfaceAppearanceCount": curr.get("surfaceAppearanceCount").and_then(Value::as_u64).unwrap_or(0),
		"emptyColorMaps": curr.get("emptyColorMaps").cloned().unwrap_or_else(|| serde_json::json!([])),
	});

	(drift, summary)
}

async fn collect_studio_only_scripts_fallback(
	core: &Arc<crate::core::Core>,
	timeout: Duration,
) -> Option<Vec<Value>> {
	let (exec_id, rx) = core.rpc().register();
	if core.try_begin_exec("edit", &exec_id).is_err() {
		core.rpc().cancel(&exec_id);
		return None;
	}

	let scan_luau = r#"
local SERVICES = {
	"ReplicatedFirst", "ReplicatedStorage", "ServerScriptService",
	"ServerStorage", "StarterGui", "StarterPack", "StarterPlayer",
	"Workspace", "Lighting", "SoundService",
}
local found = {}
for _, svcName in ipairs(SERVICES) do
	local okSvc, svc = pcall(function() return game:GetService(svcName) end)
	if okSvc and svc then
		local function walk(parent, prefix)
			for _, child in ipairs(parent:GetChildren()) do
				if string.sub(child.Name, 1, 17) == "__PolarisPlaytest" then
					continue
				end
				local fullPath = prefix .. "." .. child.Name
				if child:IsA("LuaSourceContainer") then
					table.insert(found, {
						kind = "remove",
						name = child.Name,
						className = child.ClassName,
						path = fullPath,
						properties = {},
					})
				end
				if #child:GetChildren() > 0 then
					walk(child, fullPath)
				end
			end
		end
		walk(svc, svcName)
	end
end
return found
"#;

	let timeout_ms = timeout.as_millis().min(10_000) as u64;
	if core
		.queue()
		.push_to_role(
			ExecuteCode {
				code: scan_luau.to_owned(),
				request_id: Some(exec_id.clone()),
				mode: Some(String::from("edit")),
				rollback: false,
				timeout_ms: Some(timeout_ms),
			},
			"edit",
		)
		.is_err()
	{
		core.end_exec("edit", &exec_id);
		core.rpc().cancel(&exec_id);
		return None;
	}

	let rpc = core.rpc();
	let id_clone = exec_id.clone();
	let wait_res = web::block(move || rpc.wait_json(&id_clone, rx, Duration::from_millis(timeout_ms + 1000))).await;
	core.end_exec("edit", &exec_id);

	let Ok(Ok(exec_val)) = wait_res else {
		return None;
	};
	if exec_val.get("ok").and_then(Value::as_bool) != Some(true) {
		return None;
	}
	let studio_scripts = exec_val.get("result").and_then(Value::as_array)?;

	let local_map = core.collect_project_map(true, None, 10_000, false);
	let local_paths: std::collections::HashSet<String> = local_map
		.get("entries")
		.and_then(Value::as_array)
		.map(|arr| {
			arr.iter()
				.filter_map(|e| e.get("robloxPath").and_then(Value::as_str).map(str::to_owned))
				.collect()
		})
		.unwrap_or_default();

	let missing: Vec<Value> = studio_scripts
		.iter()
		.filter(|item| {
			item.get("path")
				.and_then(Value::as_str)
				.is_some_and(|p| !local_paths.contains(p))
		})
		.cloned()
		.collect();

	Some(missing)
}

#[post("/diff")]
pub async fn diff(
	http_request: HttpRequest,
	body: web::Json<DiffBody>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	trace!("Received request: diff");

	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let core = match router.resolve_for_project_sync(&http_request, body.scripts_only, false) {
		Ok(core) => core,
		Err((status, code, err)) => {
			return HttpResponse::build(status).json(serde_json::json!({
				"ok": false,
				"errorCode": code,
				"error": err,
			}));
		}
	};

	if !core.queue().has_client_with_role("edit") {
		return HttpResponse::ServiceUnavailable().json(serde_json::json!({
			"ok": false,
			"errorCode": "STUDIO_NOT_CONNECTED",
			"error": "No Studio editor connected to compute live diff",
		}));
	}

	let scripts_only = body.scripts_only.unwrap_or_else(|| core.scripts_only());
	let include_visual = body.include_visual;
	if scripts_only {
		// Ensure the in-memory Tree reflects the latest disk edits before diffing against Studio
		let _ = core.rescan_disk(Some(true), false);
	}
	let (request_id, rx) = core.rpc().register();

	if let Err(err) = core.queue().push_to_role(
		DiffRequest {
			request_id: request_id.clone(),
			scripts_only,
			include_visual,
		},
		"edit",
	) {
		core.rpc().cancel(&request_id);
		return HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		}));
	}

	let rpc = core.rpc();
	let timeout = Duration::from_millis(body.timeout_ms.clamp(500, 120_000));
	let id_clone = request_id.clone();

	match web::block(move || rpc.wait_json(&id_clone, rx, timeout)).await {
		Ok(Ok(mut value)) => {
			let studio_diff_v2 = value
				.as_object_mut()
				.and_then(|o| o.remove("studioDiffV2"))
				.and_then(|v| v.as_bool())
				.unwrap_or(false);

			// Older Studio plugins passed `clientPriority = false` to `Processor:diff`,
			// causing `$ignoreUnknownInstances: true` to hide Studio-only scripts when
			// local disk is empty. Fall back to a read-only script inventory diff.
			let removals_empty = value
				.get("removals")
				.and_then(Value::as_array)
				.is_none_or(Vec::is_empty);
			if scripts_only && !studio_diff_v2 && removals_empty && value.get("ok").and_then(Value::as_bool) == Some(true)
			{
				if let Some(missing) = collect_studio_only_scripts_fallback(&core, timeout).await {
					if !missing.is_empty() {
						if let Some(obj) = value.as_object_mut() {
							obj.insert(String::from("removals"), Value::Array(missing));
						}
					}
				}
			}

			if scripts_only && value.get("ok").and_then(Value::as_bool) == Some(true) {
				let local_scripts = core.collect_script_hashes();
				let by_inst: std::collections::HashMap<String, crate::server::VerifySyncEntry> = local_scripts
					.into_iter()
					.map(|e| (baseline::normalize_instance_path(&e.path), e))
					.collect();
				let baseline_opt = core.load_baseline();

				// If an older Studio plugin omitted `studioSha` on `updates`, query only those scripts.
				let mut fallback_studio_sha: std::collections::HashMap<String, String> =
					std::collections::HashMap::new();
				if let Some(updates_arr) = value.get("updates").and_then(Value::as_array) {
					let missing_verify: Vec<crate::server::VerifySyncEntry> = updates_arr
						.iter()
						.filter(|item| item.get("studioSha").and_then(Value::as_str).is_none())
						.filter_map(|item| {
							let raw_path = item.get("path").and_then(Value::as_str)?;
							let norm = baseline::normalize_instance_path(raw_path);
							by_inst.get(&norm).cloned()
						})
						.collect();
					if !missing_verify.is_empty() {
						let (v_id, v_rx) = core.rpc().register();
						if core
							.queue()
							.push_to_role(
								VerifySyncRequest {
									request_id: v_id.clone(),
									scripts: missing_verify,
									validate: false,
								},
								"edit",
							)
							.is_ok()
						{
							let rpc_v = core.rpc();
							let v_clone = v_id.clone();
							if let Ok(Ok(v_val)) = web::block(move || rpc_v.wait_json(&v_clone, v_rx, timeout)).await {
								for m in parse_mismatched(&v_val) {
									if let Some(sh) = m.studio_hash {
										fallback_studio_sha.insert(baseline::normalize_instance_path(&m.path), sh);
									}
								}
							}
						} else {
							core.rpc().cancel(&v_id);
						}
					}
				}

				let mut structured_changes: Vec<DiffScriptChange> = Vec::new();
				let mut seen_keys: std::collections::HashSet<(String, String)> = std::collections::HashSet::new();

				if let Some(adds) = value.get("additions").and_then(Value::as_array) {
					for item in adds {
						let raw_path = item
							.get("path")
							.or_else(|| item.get("name"))
							.and_then(Value::as_str)
							.unwrap_or("");
						if raw_path.is_empty() {
							continue;
						}
						let norm_path = baseline::normalize_instance_path(raw_path);
						let cls = item.get("className").and_then(Value::as_str).unwrap_or("");
						let local = by_inst.get(&norm_path);
						if !util::is_script(cls) && local.is_none() {
							continue;
						}
						if !seen_keys.insert((norm_path.clone(), String::from("disk_only"))) {
							continue;
						}
						let file = local.map(|e| e.file.clone()).or_else(|| {
							baseline_opt
								.as_ref()
								.and_then(|b| b.file_for_instance(&norm_path).map(str::to_owned))
						});
						let disk_sha = local.map(|e| e.disk_hash.clone());
						let baseline_sha = baseline_opt.as_ref().and_then(|b| {
							b.get_sha_by_file_or_instance(file.as_deref(), &norm_path)
								.map(str::to_owned)
						});
						structured_changes.push(DiffScriptChange {
							file,
							instance_path: norm_path,
							kind: String::from("disk_only"),
							studio_sha: None,
							disk_sha,
							baseline_sha,
						});
					}
				}

				if let Some(upds) = value.get("updates").and_then(Value::as_array) {
					for item in upds {
						let raw_path = item
							.get("path")
							.or_else(|| item.get("name"))
							.and_then(Value::as_str)
							.unwrap_or("");
						if raw_path.is_empty() {
							continue;
						}
						let norm_path = baseline::normalize_instance_path(raw_path);
						let cls = item.get("className").and_then(Value::as_str).unwrap_or("");
						let local = by_inst.get(&norm_path);
						if !util::is_script(cls) && local.is_none() {
							continue;
						}
						if !seen_keys.insert((norm_path.clone(), String::from("modified"))) {
							continue;
						}
						let file = local.map(|e| e.file.clone()).or_else(|| {
							baseline_opt
								.as_ref()
								.and_then(|b| b.file_for_instance(&norm_path).map(str::to_owned))
						});
						let disk_sha = local.map(|e| e.disk_hash.clone());
						let studio_sha = item
							.get("studioSha")
							.and_then(Value::as_str)
							.map(str::to_owned)
							.or_else(|| fallback_studio_sha.get(&norm_path).cloned());
						let baseline_sha = baseline_opt.as_ref().and_then(|b| {
							b.get_sha_by_file_or_instance(file.as_deref(), &norm_path)
								.map(str::to_owned)
						});
						structured_changes.push(DiffScriptChange {
							file,
							instance_path: norm_path,
							kind: String::from("modified"),
							studio_sha,
							disk_sha,
							baseline_sha,
						});
					}
				}

				if let Some(rems) = value.get("removals").and_then(Value::as_array) {
					for item in rems {
						let raw_path = item
							.get("path")
							.or_else(|| item.get("name"))
							.and_then(Value::as_str)
							.unwrap_or("");
						if raw_path.is_empty() {
							continue;
						}
						let norm_path = baseline::normalize_instance_path(raw_path);
						let cls = item.get("className").and_then(Value::as_str).unwrap_or("");
						if !cls.is_empty() && !util::is_script(cls) {
							continue;
						}
						if !seen_keys.insert((norm_path.clone(), String::from("studio_only"))) {
							continue;
						}
						let file = baseline_opt
							.as_ref()
							.and_then(|b| b.file_for_instance(&norm_path).map(str::to_owned));
						let studio_sha = item.get("studioSha").and_then(Value::as_str).map(str::to_owned);
						let baseline_sha = baseline_opt.as_ref().and_then(|b| {
							b.get_sha_by_file_or_instance(file.as_deref(), &norm_path)
								.map(str::to_owned)
						});
						structured_changes.push(DiffScriptChange {
							file,
							instance_path: norm_path,
							kind: String::from("studio_only"),
							studio_sha,
							disk_sha: None,
							baseline_sha,
						});
					}
				}

				structured_changes.sort_by(|a, b| {
					a.instance_path
						.cmp(&b.instance_path)
						.then_with(|| a.kind.cmp(&b.kind))
				});

				if let Some(obj) = value.as_object_mut() {
					obj.insert(
						String::from("changes"),
						serde_json::to_value(&structured_changes).unwrap_or_else(|_| serde_json::json!([])),
					);
				}
			}

			if include_visual {
				if let Some(curr_visual) = value.as_object_mut().and_then(|o| o.remove("visualState")) {
					if !curr_visual.is_null() {
						let prev_visual = core.swap_last_visual_state(curr_visual.clone());
						let (drift, summary) = compute_visual_drift_and_summary(prev_visual.as_ref(), &curr_visual);
						if let Some(obj) = value.as_object_mut() {
							obj.insert(String::from("visualDrift"), Value::Array(drift));
							obj.insert(String::from("visualSummary"), summary);
						}
					}
				}
			}
			// Record full post-pull script SHA-256 baseline on successful non-dry-run pull
			if value.get("ok").and_then(Value::as_bool) == Some(true) {
				let _ = core.record_baseline_from_tree("pull");
			}

			HttpResponse::Ok().json(value)
		}
		Ok(Err(err)) => HttpResponse::GatewayTimeout().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		})),
		Err(err) => HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		})),
	}
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullBody {
	#[serde(default)]
	scripts_only: Option<bool>,
	#[serde(default)]
	dry_run: bool,
	#[serde(default = "default_timeout_ms")]
	timeout_ms: u64,
}

#[post("/pull")]
pub async fn pull(
	http_request: HttpRequest,
	body: web::Json<PullBody>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	trace!("Received request: pull");

	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let core = match router.resolve_for_project_sync(&http_request, body.scripts_only, false) {
		Ok(core) => core,
		Err((status, code, err)) => {
			return HttpResponse::build(status).json(serde_json::json!({
				"ok": false,
				"errorCode": code,
				"error": err,
			}));
		}
	};

	if !core.queue().has_client_with_role("edit") {
		return HttpResponse::ServiceUnavailable().json(serde_json::json!({
			"ok": false,
			"errorCode": "STUDIO_NOT_CONNECTED",
			"error": "No Studio editor connected to pull from",
		}));
	}

	let scripts_only = body.scripts_only.unwrap_or_else(|| core.scripts_only());
	let _pull_guard = if !body.dry_run {
		Some(core.begin_pull_session())
	} else {
		None
	};
	let (request_id, rx) = core.rpc().register();

	if let Err(err) = core.queue().push_to_role(
		PullRequest {
			request_id: request_id.clone(),
			scripts_only,
			dry_run: body.dry_run,
		},
		"edit",
	) {
		core.rpc().cancel(&request_id);
		return HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		}));
	}

	let rpc = core.rpc();
	let timeout = Duration::from_millis(body.timeout_ms.clamp(500, 120_000));
	let id_clone = request_id.clone();

	match web::block(move || rpc.wait_json(&id_clone, rx, timeout)).await {
		Ok(Ok(mut value)) => {
			if body.dry_run {
				if let Some(obj) = value.as_object_mut() {
					obj.insert(String::from("filesWritten"), serde_json::json!(0));
					obj.insert(String::from("writtenPaths"), serde_json::json!([]));
				}
				return HttpResponse::Ok().json(value);
			}

			let report = core.take_pull_write_report();
			let workspace_dir = core.project().workspace_dir.clone();
			let mut verified_paths: Vec<String> = Vec::new();
			for rel in &report.written_paths {
				let candidate = {
					let p = PathBuf::from(rel);
					if p.is_absolute() {
						p
					} else {
						workspace_dir.join(&p)
					}
				};
				if candidate.is_file() || core.vfs().is_file(&candidate) {
					verified_paths.push(rel.clone());
				}
			}
			let files_written = verified_paths.len();
			let sample_paths: Vec<String> = verified_paths.iter().take(50).cloned().collect();

			let reported_ok = value.get("ok").and_then(Value::as_bool).unwrap_or(false);
			let additions = value.get("additions").and_then(Value::as_u64).unwrap_or(0);
			let updates = value.get("updates").and_then(Value::as_u64).unwrap_or(0);

			if let Some(obj) = value.as_object_mut() {
				obj.insert(String::from("filesWritten"), serde_json::json!(files_written));
				obj.insert(String::from("writtenPaths"), serde_json::json!(sample_paths));
				if !report.errors.is_empty() {
					obj.insert(String::from("writeErrors"), serde_json::json!(report.errors));
				}

				if let Some(ref reason) = report.rejected_reason {
					obj.insert(String::from("ok"), serde_json::json!(false));
					obj.insert(String::from("errorCode"), serde_json::json!("PULL_WRITE_REJECTED"));
					obj.insert(String::from("error"), serde_json::json!(reason));
				} else if reported_ok && (additions > 0 || updates > 0) && files_written == 0 {
					let detail = if report.errors.is_empty() {
						format!(
							"Studio reported +{additions} ~{updates} changes to pull, but 0 files were written to disk under {}. Check default.project.json $path mappings and daemon write logs.",
							util::strip_verbatim_prefix(&workspace_dir).display()
						)
					} else {
						format!(
							"Studio reported +{additions} ~{updates} changes to pull, but 0 files were written to disk: {}",
							report.errors.join("; ")
						)
					};
					obj.insert(String::from("ok"), serde_json::json!(false));
					obj.insert(
						String::from("errorCode"),
						serde_json::json!("PULL_ZERO_FILES_WRITTEN"),
					);
					obj.insert(String::from("error"), serde_json::json!(detail));
				}
			}

			// Record full post-pull script SHA-256 baseline on successful non-dry-run pull
			if value.get("ok").and_then(Value::as_bool) == Some(true) {
				let _ = core.record_baseline_from_tree("pull");
			}

			HttpResponse::Ok().json(value)
		}
		Ok(Err(err)) => HttpResponse::GatewayTimeout().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		})),
		Err(err) => HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		})),
	}
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SyncFileBody {
	path: PathBuf,
	#[serde(default = "default_direction")]
	direction: String,
	#[serde(default)]
	expected_hash: Option<String>,
	#[serde(default)]
	force: bool,
	#[serde(default = "default_true")]
	fail_on_remote_drift: bool,
	#[serde(default)]
	force_overwrite: bool,
	#[serde(default = "default_true")]
	validate: bool,
	#[serde(default = "default_timeout_ms")]
	timeout_ms: u64,
}

fn default_direction() -> String {
	String::from("push")
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SyncFileResponse {
	ok: bool,
	path: String,
	direction: String,
	changed: bool,
	drift: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	disk_hash: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	studio_hash: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	expected_hash: Option<String>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	validation_errors: Vec<SyntaxIssue>,
	#[serde(skip_serializing_if = "Option::is_none")]
	error: Option<String>,
}

/// Atomic single-file synchronization with SHA-256 checksum & drift detection.
#[post("/sync-file")]
pub async fn sync_file(
	http_request: HttpRequest,
	body: web::Json<SyncFileBody>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	trace!("Received request: sync-file");

	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let require_write_binding =
		body.direction.eq_ignore_ascii_case("push") || body.direction.eq_ignore_ascii_case("auto");
	let core = match router.resolve_for_project_sync(&http_request, None, require_write_binding) {
		Ok(core) => core,
		Err((status, _code, err)) => {
			return HttpResponse::build(status).json(SyncFileResponse {
				ok: false,
				path: body.path.to_string_lossy().to_string(),
				direction: body.direction.clone(),
				changed: false,
				drift: false,
				disk_hash: None,
				studio_hash: None,
				expected_hash: body.expected_hash.clone(),
				validation_errors: Vec::new(),
				error: Some(err),
			});
		}
	};

	let enforce_drift_guard = body.fail_on_remote_drift && !body.force_overwrite && !body.force;

	if body.direction.eq_ignore_ascii_case("push") || body.direction.eq_ignore_ascii_case("auto") {
		if core.is_in_play_mode() {
			return HttpResponse::Conflict().json(serde_json::json!({
				"ok": false,
				"errorCode": "IN_PLAY_MODE",
				"path": body.path.to_string_lossy(),
				"direction": body.direction,
				"changed": false,
				"drift": false,
				"error": "Cannot sync-file while Studio is in Playtest mode",
			}));
		}
		if let Err((code, reason)) = core.check_write_place_binding() {
			return HttpResponse::Conflict().json(serde_json::json!({
				"ok": false,
				"errorCode": code,
				"path": body.path.to_string_lossy(),
				"direction": body.direction,
				"changed": false,
				"drift": false,
				"error": reason,
			}));
		}
	}

	let full_path = if body.path.is_absolute() {
		body.path.clone()
	} else {
		core.project().workspace_dir.join(&body.path)
	};
	let path_str = full_path.to_string_lossy().to_string();

	let disk_content = fs::read_to_string(&full_path).ok();
	let disk_hash = disk_content.as_deref().map(hash::sha256_source);

	// Check expected hash on disk before proceeding (optimistic concurrency control)
	if let (Some(expected), Some(actual)) = (&body.expected_hash, &disk_hash) {
		if !body.force && expected.to_lowercase() != actual.to_lowercase() {
			return HttpResponse::Conflict().json(SyncFileResponse {
				ok: false,
				path: path_str,
				direction: body.direction.clone(),
				changed: false,
				drift: true,
				disk_hash,
				studio_hash: None,
				expected_hash: Some(expected.clone()),
				validation_errors: Vec::new(),
				error: Some(String::from(
					"Disk checksum mismatch (file changed since expectedHash); pass --force to override",
				)),
			});
		}
	}

	// Validate Luau syntax before pushing
	if body.validate && body.direction != "pull" {
		if let Some(ref content) = disk_content {
			let ext = full_path.extension().and_then(|e| e.to_str()).unwrap_or("");
			if ext == "luau" || ext == "lua" {
				let issues = luau_check::validate_luau(content, Some(&path_str));
				if !issues.is_empty() {
					return HttpResponse::BadRequest().json(SyncFileResponse {
						ok: false,
						path: path_str,
						direction: body.direction.clone(),
						changed: false,
						drift: false,
						disk_hash,
						studio_hash: None,
						expected_hash: body.expected_hash.clone(),
						validation_errors: issues,
						error: Some(String::from("Luau syntax validation failed; sync-file aborted")),
					});
				}
			}
		}
	}

	if !core.queue().has_client_with_role("edit") {
		return HttpResponse::ServiceUnavailable().json(SyncFileResponse {
			ok: false,
			path: path_str,
			direction: body.direction.clone(),
			changed: false,
			drift: false,
			disk_hash,
			studio_hash: None,
			expected_hash: body.expected_hash.clone(),
			validation_errors: Vec::new(),
			error: Some(String::from("No Studio editor connected")),
		});
	}

	let instance_id = match core.find_ref_for_path(&full_path) {
		Some(id) => id,
		None if body.direction != "pull" && full_path.exists() => {
			// Freshly created file not yet processed by the 100ms watcher: rescan once and push!
			let rescan = core.rescan_disk(Some(false), body.validate);
			match rescan {
				Ok((new_changes, issues)) => {
					if !issues.is_empty() && body.validate {
						return HttpResponse::BadRequest().json(SyncFileResponse {
							ok: false,
							path: path_str,
							direction: body.direction.clone(),
							changed: false,
							drift: false,
							disk_hash,
							studio_hash: None,
							expected_hash: body.expected_hash.clone(),
							validation_errors: issues,
							error: Some(String::from("Luau syntax validation failed during rescan")),
						});
					}
					if let Some(id) = core.find_ref_for_path(&full_path) {
						// Only attach the target addition subtree; never leak unrelated dirty edits/removals
						let mut target_changes = Changes::new();
						for snap in new_changes.additions {
							if snapshot_contains_id(&snap, id) {
								target_changes.additions.push(snap);
							}
						}
						if !target_changes.is_empty() {
							let timeout = Duration::from_millis(body.timeout_ms.clamp(500, 120_000));
							let workspace_dir = core.project().workspace_dir.clone();
							let rel_file = baseline::normalize_script_path(
								&full_path
									.strip_prefix(&workspace_dir)
									.unwrap_or(&full_path)
									.to_string_lossy(),
							);
							let inst_path = core.instance_path_for_ref(id).unwrap_or_else(|| rel_file.clone());

							if enforce_drift_guard && core.is_script_ref(id) {
								if let Some(ref d_hash) = disk_hash {
									let verify_entry = crate::server::VerifySyncEntry {
										id,
										file: rel_file.clone(),
										path: inst_path.clone(),
										disk_hash: d_hash.clone(),
									};
									let (req_id, rx) = core.rpc().register();
									let _ = core.queue().push_to_role(
										VerifySyncRequest {
											request_id: req_id.clone(),
											scripts: vec![verify_entry.clone()],
											validate: false,
										},
										"edit",
									);
									let rpc = core.rpc();
									let id_clone = req_id.clone();
									let pre_val = web::block(move || rpc.wait_json(&id_clone, rx, timeout))
										.await
										.ok()
										.and_then(Result::ok);
									let Some(ref val) = pre_val else {
										return HttpResponse::ServiceUnavailable().json(serde_json::json!({
											"ok": false,
											"errorCode": "REMOTE_DRIFT_CHECK_FAILED",
											"path": path_str,
											"direction": "push",
											"changed": false,
											"drift": true,
											"diskHash": disk_hash,
											"error": "Could not verify live Studio SHA-256 before syncing new file; aborted without mutating Studio.",
										}));
									};
									let pre_mism = parse_mismatched(val);
									let baseline_opt = core.load_baseline();
									let drifted = evaluate_script_drift_against_baseline(
										&[verify_entry],
										&[],
										&pre_mism,
										baseline_opt.as_ref(),
									);
									if !drifted.is_empty() {
										return HttpResponse::Conflict().json(serde_json::json!({
											"ok": false,
											"errorCode": "REMOTE_STUDIO_DRIFT",
											"path": path_str,
											"direction": "push",
											"changed": false,
											"drift": true,
											"diskHash": disk_hash,
											"studioHash": drifted[0].studio_sha,
											"driftedScripts": drifted,
											"error": "Remote Studio drift detected on target script; sync-file aborted without mutating Studio. Run `polaris pull` first or pass `--force-overwrite`.",
										}));
									}
								}
							}

							let _ = core.queue().push_to_role(SyncChanges(target_changes), "edit");
							let (ack_id, ack_rx) = core.rpc().register();
							let _ = core.queue().push_to_role(
								SyncAckRequest {
									request_id: ack_id.clone(),
								},
								"edit",
							);
							let rpc = core.rpc();
							let ack_clone = ack_id.clone();
							let _ = web::block(move || rpc.wait_json(&ack_clone, ack_rx, timeout)).await;
							if let Some(ref h) = disk_hash {
								let _ = core.update_baseline_entries(
									"sync-file",
									&[(rel_file, Some(inst_path), h.clone())],
									&[],
								);
							}
							return HttpResponse::Ok().json(SyncFileResponse {
								ok: true,
								path: path_str,
								direction: String::from("push"),
								changed: true,
								drift: false,
								disk_hash: disk_hash.clone(),
								studio_hash: disk_hash,
								expected_hash: body.expected_hash.clone(),
								validation_errors: Vec::new(),
								error: None,
							});
						}
						id
					} else {
						return HttpResponse::NotFound().json(SyncFileResponse {
							ok: false,
							path: path_str,
							direction: body.direction.clone(),
							changed: false,
							drift: false,
							disk_hash,
							studio_hash: None,
							expected_hash: body.expected_hash.clone(),
							validation_errors: Vec::new(),
							error: Some(String::from("File is not mapped in the active Polaris project tree")),
						});
					}
				}
				Err(err) => {
					return HttpResponse::InternalServerError().json(SyncFileResponse {
						ok: false,
						path: path_str,
						direction: body.direction.clone(),
						changed: false,
						drift: false,
						disk_hash,
						studio_hash: None,
						expected_hash: body.expected_hash.clone(),
						validation_errors: Vec::new(),
						error: Some(err.to_string()),
					});
				}
			}
		}
		None => {
			return HttpResponse::NotFound().json(SyncFileResponse {
				ok: false,
				path: path_str,
				direction: body.direction.clone(),
				changed: false,
				drift: false,
				disk_hash,
				studio_hash: None,
				expected_hash: body.expected_hash.clone(),
				validation_errors: Vec::new(),
				error: Some(String::from("File is not mapped in the active Polaris project tree")),
			});
		}
	};

	// Ask Studio for the current source/state of this instance to detect drift
	let (inspect_id, inspect_rx) = core.rpc().register();
	if let Err(err) = core.queue().push_to_role(
		InspectFileRequest {
			request_id: inspect_id.clone(),
			instance_id,
		},
		"edit",
	) {
		core.rpc().cancel(&inspect_id);
		return HttpResponse::InternalServerError().json(SyncFileResponse {
			ok: false,
			path: path_str,
			direction: body.direction.clone(),
			changed: false,
			drift: false,
			disk_hash,
			studio_hash: None,
			expected_hash: body.expected_hash.clone(),
			validation_errors: Vec::new(),
			error: Some(err.to_string()),
		});
	}

	let rpc = core.rpc();
	let timeout = Duration::from_millis(body.timeout_ms.clamp(500, 120_000));
	let inspect_clone = inspect_id.clone();
	let inspected = match web::block(move || rpc.wait_json(&inspect_clone, inspect_rx, timeout)).await {
		Ok(Ok(val)) => match serde_json::from_value::<InspectFileResult>(val) {
			Ok(res) => res,
			Err(err) => {
				return HttpResponse::InternalServerError().json(SyncFileResponse {
					ok: false,
					path: path_str,
					direction: body.direction.clone(),
					changed: false,
					drift: false,
					disk_hash,
					studio_hash: None,
					expected_hash: body.expected_hash.clone(),
					validation_errors: Vec::new(),
					error: Some(format!("Invalid inspect response from Studio: {err}")),
				});
			}
		},
		Ok(Err(err)) => {
			return HttpResponse::GatewayTimeout().json(SyncFileResponse {
				ok: false,
				path: path_str,
				direction: body.direction.clone(),
				changed: false,
				drift: false,
				disk_hash,
				studio_hash: None,
				expected_hash: body.expected_hash.clone(),
				validation_errors: Vec::new(),
				error: Some(err.to_string()),
			});
		}
		Err(err) => {
			return HttpResponse::InternalServerError().json(SyncFileResponse {
				ok: false,
				path: path_str,
				direction: body.direction.clone(),
				changed: false,
				drift: false,
				disk_hash,
				studio_hash: None,
				expected_hash: body.expected_hash.clone(),
				validation_errors: Vec::new(),
				error: Some(err.to_string()),
			});
		}
	};

	let studio_hash = inspected.source.as_deref().map(hash::sha256_source);
	let tree_hash = {
		let tree = core.tree();
		tree.get_instance(instance_id)
			.and_then(|inst| inst.properties.get(&ustr("Source")))
			.and_then(|v| match v {
				Variant::String(s) => Some(hash::sha256_source(s)),
				_ => None,
			})
	};
	let is_script = core.is_script_ref(instance_id);
	let workspace_dir = core.project().workspace_dir.clone();
	let rel_file = baseline::normalize_script_path(
		&full_path
			.strip_prefix(&workspace_dir)
			.unwrap_or(&full_path)
			.to_string_lossy(),
	);
	let inst_path = core.instance_path_for_ref(instance_id).unwrap_or_else(|| rel_file.clone());
	let baseline_opt = core.load_baseline();
	let base_sha: Option<&str> = baseline_opt
		.as_ref()
		.and_then(|b| b.get_sha_by_file_or_instance(Some(&rel_file), &inst_path));

	let disk_changed = match base_sha {
		Some(b) if is_script => disk_hash.as_deref() != Some(b),
		_ => disk_hash != tree_hash,
	};
	let studio_changed = match base_sha {
		Some(b) if is_script => studio_hash.as_deref() != Some(b),
		_ => studio_hash.is_some() && studio_hash != tree_hash,
	};

	// Already in sync
	if disk_hash.is_some() && disk_hash == studio_hash {
		return HttpResponse::Ok().json(SyncFileResponse {
			ok: true,
			path: path_str,
			direction: body.direction.clone(),
			changed: false,
			drift: false,
			disk_hash,
			studio_hash,
			expected_hash: body.expected_hash.clone(),
			validation_errors: Vec::new(),
			error: None,
		});
	}

	let effective_direction = match body.direction.as_str() {
		"push" => {
			if is_script && enforce_drift_guard {
				if let Some(d) = baseline::check_script_drift(
					&rel_file,
					&inst_path,
					disk_hash.as_deref(),
					studio_hash.as_deref(),
					base_sha,
				) {
					return HttpResponse::Conflict().json(serde_json::json!({
						"ok": false,
						"errorCode": "REMOTE_STUDIO_DRIFT",
						"path": path_str,
						"direction": "push",
						"changed": false,
						"drift": true,
						"diskHash": disk_hash,
						"studioHash": studio_hash,
						"expectedHash": body.expected_hash,
						"driftedScripts": [d],
						"error": "Remote Studio drift detected on script; sync-file aborted without mutating Studio. Run `polaris pull` first or pass `--force-overwrite`.",
					}));
				}
			} else if studio_changed && enforce_drift_guard {
				return HttpResponse::Conflict().json(serde_json::json!({
					"ok": false,
					"errorCode": "REMOTE_STUDIO_DRIFT",
					"path": path_str,
					"direction": "push",
					"changed": false,
					"drift": true,
					"diskHash": disk_hash,
					"studioHash": studio_hash,
					"expectedHash": body.expected_hash,
					"error": "Studio copy drifted from last synced version; pull first or pass `--force-overwrite`",
				}));
			}
			"push"
		}
		"pull" => {
			if disk_changed && !body.force && !body.force_overwrite {
				return HttpResponse::Conflict().json(SyncFileResponse {
					ok: false,
					path: path_str,
					direction: String::from("pull"),
					changed: false,
					drift: true,
					disk_hash,
					studio_hash,
					expected_hash: body.expected_hash.clone(),
					validation_errors: Vec::new(),
					error: Some(String::from(
						"Disk file has local edits since last sync; push first or pass --force",
					)),
				});
			}
			"pull"
		}
		"auto" => {
			if is_script {
				match base_sha {
					Some(_) => {
						if disk_changed && studio_changed && enforce_drift_guard {
							let d = baseline::check_script_drift(
								&rel_file,
								&inst_path,
								disk_hash.as_deref(),
								studio_hash.as_deref(),
								base_sha,
							);
							return HttpResponse::Conflict().json(serde_json::json!({
								"ok": false,
								"errorCode": "REMOTE_STUDIO_DRIFT",
								"path": path_str,
								"direction": "auto",
								"changed": false,
								"drift": true,
								"diskHash": disk_hash,
								"studioHash": studio_hash,
								"expectedHash": body.expected_hash,
								"driftedScripts": d.into_iter().collect::<Vec<_>>(),
								"error": "Both disk and Studio modified this script (3-way conflict); resolve manually or pass `--direction push|pull --force-overwrite`",
							}));
						} else if studio_changed && !disk_changed {
							"pull"
						} else {
							"push"
						}
					}
					None => {
						if disk_hash.is_some() && studio_hash.is_some() && disk_hash != studio_hash && enforce_drift_guard {
							let d = baseline::check_script_drift(
								&rel_file,
								&inst_path,
								disk_hash.as_deref(),
								studio_hash.as_deref(),
								None,
							);
							return HttpResponse::Conflict().json(serde_json::json!({
								"ok": false,
								"errorCode": "REMOTE_STUDIO_DRIFT",
								"path": path_str,
								"direction": "auto",
								"changed": false,
								"drift": true,
								"diskHash": disk_hash,
								"studioHash": studio_hash,
								"expectedHash": body.expected_hash,
								"driftedScripts": d.into_iter().collect::<Vec<_>>(),
								"error": "Disk and Studio differ without a sync baseline; run `polaris pull` first or pass `--direction push|pull --force-overwrite`",
							}));
						} else if studio_hash.is_some() && disk_hash.is_none() {
							"pull"
						} else {
							"push"
						}
					}
				}
			} else if disk_changed && studio_changed && enforce_drift_guard {
				return HttpResponse::Conflict().json(SyncFileResponse {
					ok: false,
					path: path_str,
					direction: String::from("auto"),
					changed: false,
					drift: true,
					disk_hash,
					studio_hash,
					expected_hash: body.expected_hash.clone(),
					validation_errors: Vec::new(),
					error: Some(String::from(
						"Both disk and Studio modified this file (3-way conflict); resolve manually or pass --direction push|pull --force",
					)),
				});
			} else if studio_changed && !disk_changed {
				"pull"
			} else {
				"push"
			}
		}
		other => {
			return HttpResponse::BadRequest().json(SyncFileResponse {
				ok: false,
				path: path_str,
				direction: other.to_owned(),
				changed: false,
				drift: false,
				disk_hash,
				studio_hash,
				expected_hash: body.expected_hash.clone(),
				validation_errors: Vec::new(),
				error: Some(format!("Invalid direction '{other}'. Expected: push, pull, or auto")),
			});
		}
	};

	if effective_direction == "pull" {
		let Some(source) = inspected.source else {
			return HttpResponse::BadRequest().json(SyncFileResponse {
				ok: false,
				path: path_str,
				direction: String::from("pull"),
				changed: false,
				drift: false,
				disk_hash,
				studio_hash,
				expected_hash: body.expected_hash.clone(),
				validation_errors: Vec::new(),
				error: Some(String::from(
					"Instance in Studio does not expose a Source string to pull",
				)),
			});
		};

		// Atomic write: write temp file in same directory then rename
		let tmp_path = full_path.with_extension("polaris-tmp");
		if let Err(err) = fs::write(&tmp_path, source.as_bytes()).and_then(|_| fs::rename(&tmp_path, &full_path)) {
			let _ = fs::remove_file(&tmp_path);
			return HttpResponse::InternalServerError().json(SyncFileResponse {
				ok: false,
				path: path_str,
				direction: String::from("pull"),
				changed: false,
				drift: false,
				disk_hash,
				studio_hash,
				expected_hash: body.expected_hash.clone(),
				validation_errors: Vec::new(),
				error: Some(format!("Atomic write failed: {err}")),
			});
		}

		// Update in-memory Tree so subsequent hashes match
		{
			let mut tree = core.tree();
			if let Some(inst) = tree.get_instance_mut(instance_id) {
				if util::is_script(&inst.class) {
					inst.properties.insert(ustr("Source"), Variant::String(source.clone()));
				}
			}
		}

		let new_hash = Some(hash::sha256_source(&source));
		if let Some(ref h) = new_hash {
			let workspace_dir = core.project().workspace_dir.clone();
			let rel_file = baseline::normalize_script_path(
				&full_path
					.strip_prefix(&workspace_dir)
					.unwrap_or(&full_path)
					.to_string_lossy(),
			);
			let _ = core.update_baseline_entries("sync-file", &[(rel_file, None, h.clone())], &[]);
		}
		return HttpResponse::Ok().json(SyncFileResponse {
			ok: true,
			path: path_str,
			direction: String::from("pull"),
			changed: true,
			drift: false,
			disk_hash: new_hash.clone(),
			studio_hash: new_hash,
			expected_hash: body.expected_hash.clone(),
			validation_errors: Vec::new(),
			error: None,
		});
	}

	// Push direction: rebuild just this instance and send atomic update + wait for ACK
	let changes = {
		let mut tree = core.tree();
		let mut changes = read::process_changes(instance_id, &mut tree, &core.vfs()).unwrap_or_else(Changes::new);
		if changes.is_empty() {
			if let (Some(content), Some(inst)) = (&disk_content, tree.get_instance_mut(instance_id)) {
				if util::is_script(&inst.class) {
					inst.properties.insert(ustr("Source"), Variant::String(content.clone()));
					let mut upd = UpdatedSnapshot::new(instance_id);
					upd.properties = Some(inst.properties.clone());
					changes.update(upd);
				}
			}
		}
		changes
	};

	if !changes.is_empty() {
		let _ = core.queue().push_to_role(SyncChanges(changes), "edit");
		let (ack_id, ack_rx) = core.rpc().register();
		let _ = core.queue().push_to_role(
			SyncAckRequest {
				request_id: ack_id.clone(),
			},
			"edit",
		);

		let rpc = core.rpc();
		let ack_clone = ack_id.clone();
		let _ = web::block(move || rpc.wait_json(&ack_clone, ack_rx, timeout)).await;
	}

	if let Some(ref h) = disk_hash {
		let workspace_dir = core.project().workspace_dir.clone();
		let rel_file = baseline::normalize_script_path(
			&full_path
				.strip_prefix(&workspace_dir)
				.unwrap_or(&full_path)
				.to_string_lossy(),
		);
		let _ = core.update_baseline_entries("sync-file", &[(rel_file, None, h.clone())], &[]);
	}

	HttpResponse::Ok().json(SyncFileResponse {
		ok: true,
		path: path_str,
		direction: String::from("push"),
		changed: true,
		drift: false,
		disk_hash: disk_hash.clone(),
		studio_hash: disk_hash,
		expected_hash: body.expected_hash.clone(),
		validation_errors: Vec::new(),
		error: None,
	})
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RpcResultBody {
	#[serde(default)]
	client_id: Option<u32>,
	request_id: String,
	#[serde(flatten)]
	payload: Value,
}

/// Generic JSON callback used by the Studio plugin to complete `diff`, `pull`,
/// `inspect-file`, and `sync-ack` RPC requests.
#[post("/rpc/result")]
pub async fn rpc_result(
	http_request: HttpRequest,
	body: web::Json<RpcResultBody>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let core = match router.resolve(&http_request, body.client_id, None, None) {
		Ok(core) => core,
		Err(err) => return HttpResponse::NotFound().body(err),
	};

	let mut full_payload = body.payload.clone();
	if let Some(obj) = full_payload.as_object_mut() {
		obj.insert(String::from("requestId"), Value::String(body.request_id.clone()));
	}

	if core.rpc().complete(&body.request_id, full_payload) {
		HttpResponse::Ok().finish()
	} else {
		HttpResponse::NotFound().body("Unknown or expired requestId")
	}
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HeartbeatBody {
	client_id: u32,
	#[serde(default)]
	mode: Option<String>,
	#[serde(default)]
	in_playtest: Option<bool>,
	#[serde(default)]
	team_create: Option<bool>,
	#[serde(default)]
	place_id: Option<u64>,
	#[serde(default)]
	game_id: Option<u64>,
	#[serde(default)]
	client_relay_ready: Option<bool>,
}

/// Keeps a Studio client alive across Edit <-> Playtest transitions and updates
/// Team Create / mode telemetry on the daemon.
#[post("/heartbeat")]
pub async fn heartbeat(
	http_request: HttpRequest,
	body: web::Json<HeartbeatBody>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let place_id = body.place_id.filter(|&id| id != 0);
	let game_id = body.game_id.filter(|&id| id != 0);

	let core = match router.resolve(&http_request, Some(body.client_id), place_id, game_id) {
		Ok(core) => core,
		Err(err) => return HttpResponse::NotFound().body(err),
	};

	if !core.queue().is_subscribed(body.client_id) {
		return HttpResponse::Gone().body("Client is no longer subscribed; reconnect required");
	}

	core.queue().touch(body.client_id);
	let role = core.queue().listener_role(body.client_id);
	let is_play_bridge = matches!(role.as_deref(), Some("server") | Some("client"));
	if is_play_bridge {
		core.queue().set_playtest(body.client_id, true);
		core.queue().set_all_edit_playtest(true);
		if let Some(relay_ready) = body.client_relay_ready {
			core.set_client_relay_ready(relay_ready);
		}
		core.note_studio_info(place_id, game_id, Some("play"), body.team_create);
	} else {
		if let Some(in_playtest) = body.in_playtest {
			core.queue().set_playtest(body.client_id, in_playtest);
			if !in_playtest {
				core.queue().set_all_edit_playtest(false);
				core.set_client_relay_ready(false);
			}
		} else if body.mode.as_deref() == Some("edit") {
			core.queue().set_all_edit_playtest(false);
			core.set_client_relay_ready(false);
		}
		core.note_studio_info(place_id, game_id, body.mode.as_deref(), body.team_create);
	}

	HttpResponse::Ok().finish()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullInstanceBody {
	instance_path: String,
	output: PathBuf,
	#[serde(default = "default_timeout_ms")]
	timeout_ms: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotResultBody {
	#[serde(default)]
	client_id: Option<u32>,
	request_id: String,
	ok: bool,
	#[serde(default)]
	snapshot: Option<AddedSnapshot>,
	#[serde(default)]
	error: Option<String>,
}

/// Receives a full MessagePack-encoded `AddedSnapshot` from Studio for `pull-instance`.
#[post("/rpc/snapshot-result")]
pub async fn rpc_snapshot_result(
	http_request: HttpRequest,
	body: MsgPack<SnapshotResultBody>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let core = match router.resolve(&http_request, body.client_id, None, None) {
		Ok(core) => core,
		Err(err) => return HttpResponse::NotFound().body(err),
	};

	let payload = match serde_json::to_value(serde_json::json!({
		"ok": body.ok,
		"snapshot": body.snapshot,
		"error": body.error,
	})) {
		Ok(v) => v,
		Err(err) => return HttpResponse::BadRequest().body(err.to_string()),
	};

	if core.rpc().complete(&body.request_id, payload) {
		HttpResponse::Ok().finish()
	} else {
		HttpResponse::NotFound().body("Unknown or expired requestId")
	}
}

fn insert_snapshot_into_dom(dom: &mut WeakDom, parent: rbx_dom_weak::types::Ref, snap: &Snapshot) -> usize {
	let builder = InstanceBuilder::new(snap.class)
		.with_name(&snap.name)
		.with_properties(snap.properties.clone());
	let id = dom.insert(parent, builder);
	let mut count = 1;
	for child in &snap.children {
		count += insert_snapshot_into_dom(dom, id, child);
	}
	count
}

fn write_added_snapshot_file(snap: &AddedSnapshot, output: &PathBuf) -> anyhow::Result<(usize, String)> {
	let mut dom = WeakDom::new(InstanceBuilder::new("DataModel").with_name("DataModel"));
	let root = dom.root_ref();
	let top_builder = InstanceBuilder::new(snap.class)
		.with_name(&snap.name)
		.with_properties(snap.properties.clone());
	let top_id = dom.insert(root, top_builder);
	let mut count = 1;
	for child in &snap.children {
		count += insert_snapshot_into_dom(&mut dom, top_id, child);
	}

	if let Some(parent) = output.parent() {
		fs::create_dir_all(parent)?;
	}

	let ext = output
		.extension()
		.and_then(|e| e.to_str())
		.unwrap_or("rbxmx")
		.to_lowercase();

	let writer = BufWriter::new(File::create(output)?);
	if ext == "rbxm" || ext == "rbxl" {
		rbx_binary::to_writer(writer, &dom, &[top_id])?;
	} else {
		rbx_xml::to_writer_default(writer, &dom, &[top_id])?;
	}

	let bytes = fs::read(output)?;
	Ok((count, hash::sha256_hex(&bytes)))
}

#[post("/pull-instance")]
pub async fn pull_instance(
	http_request: HttpRequest,
	body: web::Json<PullInstanceBody>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	trace!("Received request: pull-instance {}", body.instance_path);

	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let core = match router.resolve(&http_request, None, None, None) {
		Ok(core) => core,
		Err(err) => {
			return HttpResponse::NotFound().json(serde_json::json!({
				"ok": false,
				"error": err,
			}));
		}
	};

	if !core.queue().has_client_with_role("edit") {
		return HttpResponse::ServiceUnavailable().json(serde_json::json!({
			"ok": false,
			"errorCode": "STUDIO_NOT_CONNECTED",
			"error": "No Studio editor connected to pull instance from",
		}));
	}

	let (request_id, rx) = core.rpc().register();
	if let Err(err) = core.queue().push_to_role(
		PullInstanceRequest {
			request_id: request_id.clone(),
			instance_path: body.instance_path.clone(),
		},
		"edit",
	) {
		core.rpc().cancel(&request_id);
		return HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		}));
	}

	let rpc = core.rpc();
	let timeout = Duration::from_millis(body.timeout_ms.clamp(500, 120_000));
	let id_clone = request_id.clone();

	match web::block(move || rpc.wait_json(&id_clone, rx, timeout)).await {
		Ok(Ok(val)) => {
			if !val["ok"].as_bool().unwrap_or(false) {
				return HttpResponse::NotFound().json(serde_json::json!({
					"ok": false,
					"instancePath": body.instance_path,
					"error": val["error"].as_str().unwrap_or("Instance not found in Studio"),
				}));
			}

			let snap: AddedSnapshot = match serde_json::from_value(val["snapshot"].clone()) {
				Ok(s) => s,
				Err(err) => {
					return HttpResponse::InternalServerError().json(serde_json::json!({
						"ok": false,
						"error": format!("Failed to decode Studio snapshot: {err}"),
					}));
				}
			};

			match write_added_snapshot_file(&snap, &body.output) {
				Ok((count, digest)) => HttpResponse::Ok().json(serde_json::json!({
					"ok": true,
					"instancePath": body.instance_path,
					"output": body.output.to_string_lossy(),
					"instanceCount": count,
					"sha256": digest,
				})),
				Err(err) => HttpResponse::InternalServerError().json(serde_json::json!({
					"ok": false,
					"error": format!("Failed to write instance file: {err}"),
				})),
			}
		}
		Ok(Err(err)) => HttpResponse::GatewayTimeout().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		})),
		Err(err) => HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		})),
	}
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PushInstanceBody {
	file: PathBuf,
	parent: String,
	#[serde(default = "default_true")]
	replace: bool,
	#[serde(default)]
	name: Option<String>,
	#[serde(default = "default_timeout_ms")]
	timeout_ms: u64,
}

fn snapshot_from_dom_preserving_refs(dom: WeakDom, id: Ref) -> (Snapshot, usize) {
	let (_, mut raw_dom) = dom.into_raw();

	fn walk(id: Ref, raw_dom: &mut AHashMap<Ref, Instance>) -> (Snapshot, usize) {
		let instance = raw_dom
			.remove(&id)
			.expect("Provided ID does not exist in the current DOM");

		let mut children = Vec::with_capacity(instance.children().len());
		let mut count = 1usize;
		for &child_id in instance.children() {
			let (child_snap, child_count) = walk(child_id, raw_dom);
			children.push(child_snap);
			count += child_count;
		}

		let snap = Snapshot::new()
			.with_id(id)
			.with_meta(Meta::new())
			.with_name(&instance.name)
			.with_class(&instance.class)
			.with_properties(instance.properties)
			.with_children(children);
		(snap, count)
	}

	walk(id, &mut raw_dom)
}

fn read_instance_file(path: &Path) -> anyhow::Result<(Snapshot, usize, String)> {
	if !path.exists() {
		anyhow::bail!("Instance file not found: {}", path.display());
	}

	let bytes = fs::read(path)?;
	let digest = hash::sha256_hex(&bytes);
	let ext = path
		.extension()
		.and_then(|e| e.to_str())
		.unwrap_or("")
		.to_ascii_lowercase();

	let dom = match ext.as_str() {
		"rbxmx" | "rbxlx" => rbx_xml::from_reader_default(bytes.as_slice())
			.map_err(|err| anyhow::anyhow!("Failed to parse XML Roblox file '{}': {err}", path.display()))?,
		"rbxm" | "rbxl" => rbx_binary::from_reader(bytes.as_slice())
			.map_err(|err| anyhow::anyhow!("Failed to parse binary Roblox file '{}': {err}", path.display()))?,
		_ => anyhow::bail!(
			"Unsupported instance file extension '.{ext}' (expected .rbxmx or .rbxm): {}",
			path.display()
		),
	};

	let root_children = dom.root().children().to_vec();
	if root_children.is_empty() {
		anyhow::bail!("Instance file '{}' contains no root instances", path.display());
	}

	let (mut snap, count) = if root_children.len() == 1 {
		snapshot_from_dom_preserving_refs(dom, root_children[0])
	} else {
		let root_ref = dom.root_ref();
		let (mut folder, cnt) = snapshot_from_dom_preserving_refs(dom, root_ref);
		folder.set_class("Folder");
		let fallback_name = path
			.file_stem()
			.and_then(|s| s.to_str())
			.filter(|s| !s.is_empty())
			.unwrap_or("ImportedModel");
		folder.set_name(fallback_name);
		(folder, cnt)
	};

	if snap.name.is_empty() {
		let fallback_name = path
			.file_stem()
			.and_then(|s| s.to_str())
			.filter(|s| !s.is_empty())
			.unwrap_or("ImportedInstance");
		snap.set_name(fallback_name);
	}

	Ok((snap, count, digest))
}

#[post("/push-instance")]
pub async fn push_instance(
	http_request: HttpRequest,
	body: web::Json<PushInstanceBody>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	trace!(
		"Received request: push-instance {} -> {}",
		body.file.display(),
		body.parent
	);

	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let core = match router.resolve(&http_request, None, None, None) {
		Ok(core) => core,
		Err(err) => {
			return HttpResponse::NotFound().json(serde_json::json!({
				"ok": false,
				"error": err,
			}));
		}
	};

	if !core.queue().has_client_with_role("edit") {
		return HttpResponse::ServiceUnavailable().json(serde_json::json!({
			"ok": false,
			"errorCode": "STUDIO_NOT_CONNECTED",
			"error": "No Studio editor connected to push instance into",
		}));
	}

	if let Err((code, reason)) = core.check_write_place_binding() {
		return HttpResponse::Conflict().json(serde_json::json!({
			"ok": false,
			"errorCode": code,
			"error": reason,
		}));
	}

	let (mut snap, file_count, digest) = match read_instance_file(&body.file) {
		Ok(res) => res,
		Err(err) => {
			return HttpResponse::BadRequest().json(serde_json::json!({
				"ok": false,
				"file": body.file.to_string_lossy(),
				"error": err.to_string(),
			}));
		}
	};

	if let Some(ref custom_name) = body.name {
		if !custom_name.trim().is_empty() {
			snap.set_name(custom_name.trim());
		}
	}

	let (request_id, rx) = core.rpc().register();
	if let Err(err) = core.queue().push_to_role(
		PushInstanceRequest {
			request_id: request_id.clone(),
			parent_path: body.parent.clone(),
			replace: body.replace,
			name_override: body.name.clone(),
			snapshot: Box::new(snap),
		},
		"edit",
	) {
		core.rpc().cancel(&request_id);
		return HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		}));
	}

	let rpc = core.rpc();
	let timeout = Duration::from_millis(body.timeout_ms.clamp(500, 120_000));
	let id_clone = request_id.clone();

	match web::block(move || rpc.wait_json(&id_clone, rx, timeout)).await {
		Ok(Ok(mut val)) => {
			if let Some(obj) = val.as_object_mut() {
				obj.insert("file".into(), serde_json::json!(body.file.to_string_lossy()));
				obj.insert("fileInstanceCount".into(), serde_json::json!(file_count));
				obj.insert("sha256".into(), serde_json::json!(digest));
			}
			let ok = val["ok"].as_bool().unwrap_or(false);
			if ok {
				HttpResponse::Ok().json(val)
			} else {
				HttpResponse::BadRequest().json(val)
			}
		}
		Ok(Err(err)) => HttpResponse::GatewayTimeout().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		})),
		Err(err) => HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		})),
	}
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavePlaceBody {
	#[serde(default)]
	notes: Option<String>,
	#[serde(default = "default_timeout_ms")]
	timeout_ms: u64,
}

#[post("/save")]
pub async fn save_place(
	http_request: HttpRequest,
	body: web::Json<SavePlaceBody>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	trace!("Received request: save");

	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let core = match router.resolve(&http_request, None, None, None) {
		Ok(core) => core,
		Err(err) => {
			return HttpResponse::NotFound().json(serde_json::json!({
				"ok": false,
				"error": err,
			}));
		}
	};

	if !core.queue().has_client_with_role("edit") {
		return HttpResponse::ServiceUnavailable().json(serde_json::json!({
			"ok": false,
			"errorCode": "STUDIO_NOT_CONNECTED",
			"error": "No Studio editor connected to save",
		}));
	}

	let (request_id, rx) = core.rpc().register();
	if let Err(err) = core.queue().push_to_role(
		SavePlaceRequest {
			request_id: request_id.clone(),
			notes: body.notes.clone(),
		},
		"edit",
	) {
		core.rpc().cancel(&request_id);
		return HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		}));
	}

	let rpc = core.rpc();
	let timeout = Duration::from_millis(body.timeout_ms.clamp(500, 120_000));
	let id_clone = request_id.clone();

	match web::block(move || rpc.wait_json(&id_clone, rx, timeout)).await {
		Ok(Ok(value)) => HttpResponse::Ok().json(value),
		Ok(Err(err)) => HttpResponse::GatewayTimeout().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		})),
		Err(err) => HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		})),
	}
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TreeBody {
	#[serde(default = "default_game_path")]
	path: String,
	#[serde(default = "default_tree_depth")]
	depth: usize,
	#[serde(default)]
	class_filter: Option<Vec<String>>,
	#[serde(default = "default_max_nodes")]
	max_nodes: usize,
	#[serde(default)]
	max_children: Option<usize>,
	#[serde(default)]
	scripts_only: bool,
	#[serde(default)]
	bounds: bool,
	#[serde(default = "default_push_mode")]
	mode: String,
	#[serde(default = "default_timeout_ms")]
	timeout_ms: u64,
}

fn default_game_path() -> String {
	String::from("game")
}

fn default_tree_depth() -> usize {
	2
}

fn default_max_nodes() -> usize {
	60
}

#[post("/tree")]
pub async fn studio_tree(
	http_request: HttpRequest,
	body: web::Json<TreeBody>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let core = match router.resolve(&http_request, None, None, None) {
		Ok(core) => core,
		Err(err) => return HttpResponse::NotFound().json(serde_json::json!({ "ok": false, "error": err })),
	};

	let role = match body.mode.as_str() {
		"edit" | "server" | "client" => body.mode.as_str(),
		other => {
			return HttpResponse::BadRequest().json(serde_json::json!({
				"ok": false,
				"errorCode": "INVALID_MODE",
				"error": format!("Invalid mode '{other}'"),
			}));
		}
	};

	if !core.queue().has_client_with_role(role) {
		return HttpResponse::ServiceUnavailable().json(serde_json::json!({
			"ok": false,
			"errorCode": "STUDIO_NOT_CONNECTED",
			"error": format!("No Studio client connected with role '{role}'"),
		}));
	}

	let (request_id, rx) = core.rpc().register();
	if let Err(err) = core.queue().push_to_role(
		TreeRequest {
			request_id: request_id.clone(),
			path: body.path.clone(),
			depth: body.depth.clamp(0, 6),
			class_filter: body.class_filter.clone(),
			max_nodes: body.max_nodes.clamp(1, 250),
			max_children: body.max_children.map(|v| v.clamp(4, 100)),
			scripts_only: body.scripts_only,
			bounds: body.bounds,
		},
		role,
	) {
		core.rpc().cancel(&request_id);
		return HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		}));
	}

	let rpc = core.rpc();
	let timeout = Duration::from_millis(body.timeout_ms.clamp(500, 60_000));
	let id_clone = request_id.clone();

	match web::block(move || rpc.wait_json(&id_clone, rx, timeout)).await {
		Ok(Ok(value)) => HttpResponse::Ok().json(value),
		Ok(Err(err)) => HttpResponse::GatewayTimeout().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		})),
		Err(err) => HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		})),
	}
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InspectBody {
	#[serde(default)]
	path: String,
	#[serde(default)]
	paths: Option<Vec<String>>,
	#[serde(default)]
	properties: Option<Vec<String>>,
	#[serde(default)]
	include_source: bool,
	#[serde(default)]
	include_children: bool,
	#[serde(default)]
	start_line: Option<usize>,
	#[serde(default)]
	end_line: Option<usize>,
	#[serde(default)]
	around_line: Option<usize>,
	#[serde(default)]
	context_lines: Option<usize>,
	#[serde(default = "default_push_mode")]
	mode: String,
	#[serde(default = "default_timeout_ms")]
	timeout_ms: u64,
}

#[post("/inspect")]
pub async fn studio_inspect(
	http_request: HttpRequest,
	body: web::Json<InspectBody>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let core = match router.resolve(&http_request, None, None, None) {
		Ok(core) => core,
		Err(err) => return HttpResponse::NotFound().json(serde_json::json!({ "ok": false, "error": err })),
	};

	let role = match body.mode.as_str() {
		"edit" | "server" | "client" => body.mode.as_str(),
		other => {
			return HttpResponse::BadRequest().json(serde_json::json!({
				"ok": false,
				"errorCode": "INVALID_MODE",
				"error": format!("Invalid mode '{other}'"),
			}));
		}
	};

	if body.path.is_empty() && body.paths.as_ref().is_none_or(Vec::is_empty) {
		return HttpResponse::BadRequest().json(serde_json::json!({
			"ok": false,
			"error": "Provide either 'path' or a non-empty 'paths' array",
		}));
	}

	if !core.queue().has_client_with_role(role) {
		return HttpResponse::ServiceUnavailable().json(serde_json::json!({
			"ok": false,
			"errorCode": "STUDIO_NOT_CONNECTED",
			"error": format!("No Studio client connected with role '{role}'"),
		}));
	}

	let (request_id, rx) = core.rpc().register();
	if let Err(err) = core.queue().push_to_role(
		InspectInstanceRequest {
			request_id: request_id.clone(),
			path: body.path.clone(),
			paths: body.paths.clone(),
			properties: body.properties.clone(),
			include_source: body.include_source || body.around_line.is_some(),
			include_children: body.include_children,
			start_line: body.start_line,
			end_line: body.end_line,
			around_line: body.around_line,
			context_lines: body.context_lines,
		},
		role,
	) {
		core.rpc().cancel(&request_id);
		return HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		}));
	}

	let rpc = core.rpc();
	let timeout = Duration::from_millis(body.timeout_ms.clamp(500, 60_000));
	let id_clone = request_id.clone();

	match web::block(move || rpc.wait_json(&id_clone, rx, timeout)).await {
		Ok(Ok(mut value)) => {
			if let Some(full) = value.get("fullName").and_then(Value::as_str).map(str::to_owned) {
				if let Some(local) = core.resolve_studio_path_to_file(&full) {
					if let Some(obj) = value.as_object_mut() {
						obj.insert("localFile".into(), Value::String(local));
					}
				}
			}
			// Record full post-pull script SHA-256 baseline on successful non-dry-run pull
			if value.get("ok").and_then(Value::as_bool) == Some(true) {
				let _ = core.record_baseline_from_tree("pull");
			}

			HttpResponse::Ok().json(value)
		}
		Ok(Err(err)) => HttpResponse::GatewayTimeout().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		})),
		Err(err) => HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		})),
	}
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LogsBody {
	#[serde(default = "default_log_level")]
	level: String,
	#[serde(default = "default_log_limit")]
	limit: usize,
	#[serde(default)]
	contains: Option<String>,
	#[serde(default)]
	clear: bool,
	#[serde(default = "default_push_mode")]
	mode: String,
	#[serde(default)]
	since_ts: Option<u64>,
	#[serde(default)]
	include_history: bool,
	#[serde(default = "default_timeout_ms")]
	timeout_ms: u64,
}

fn default_log_level() -> String {
	String::from("warn")
}

fn default_log_limit() -> usize {
	30
}

#[post("/logs")]
pub async fn studio_logs(
	http_request: HttpRequest,
	body: web::Json<LogsBody>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let core = match router.resolve(&http_request, None, None, None) {
		Ok(core) => core,
		Err(err) => return HttpResponse::NotFound().json(serde_json::json!({ "ok": false, "error": err })),
	};

	if body.mode.eq_ignore_ascii_case("lastPlaytest") || body.mode.eq_ignore_ascii_case("playtest") {
		let val = core.query_playtest_logs(&body.level, body.limit, body.contains.as_deref(), None, body.clear);
		return HttpResponse::Ok().json(val);
	}

	let role = match body.mode.as_str() {
		"edit" | "server" | "client" => body.mode.as_str(),
		other => {
			return HttpResponse::BadRequest().json(serde_json::json!({
				"ok": false,
				"errorCode": "INVALID_MODE",
				"error": format!("Invalid mode '{other}'"),
			}));
		}
	};

	if !core.queue().has_client_with_role(role) {
		// If Playtest just stopped and the caller asked for server/client logs,
		// return the cached logs from the last Playtest instead of failing.
		if (role == "server" || role == "client") && core.has_playtest_logs() {
			let val = core.query_playtest_logs(
				&body.level,
				body.limit,
				body.contains.as_deref(),
				Some(role),
				body.clear,
			);
			return HttpResponse::Ok().json(val);
		}
		return HttpResponse::ServiceUnavailable().json(serde_json::json!({
			"ok": false,
			"errorCode": "STUDIO_NOT_CONNECTED",
			"error": format!("No Studio client connected with role '{role}'"),
		}));
	}

	let (request_id, rx) = core.rpc().register();
	if let Err(err) = core.queue().push_to_role(
		GetLogsRequest {
			request_id: request_id.clone(),
			level: body.level.clone(),
			limit: body.limit.clamp(1, 200),
			contains: body.contains.clone(),
			clear: body.clear,
			since_ts: body.since_ts,
			include_history: body.include_history,
		},
		role,
	) {
		core.rpc().cancel(&request_id);
		return HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		}));
	}

	let rpc = core.rpc();
	let timeout = Duration::from_millis(body.timeout_ms.clamp(500, 60_000));
	let id_clone = request_id.clone();

	match web::block(move || rpc.wait_json(&id_clone, rx, timeout)).await {
		Ok(Ok(mut value)) => {
			core.enrich_log_value(&mut value);
			// Record full post-pull script SHA-256 baseline on successful non-dry-run pull
			if value.get("ok").and_then(Value::as_bool) == Some(true) {
				let _ = core.record_baseline_from_tree("pull");
			}

			HttpResponse::Ok().json(value)
		}
		Ok(Err(err)) => HttpResponse::GatewayTimeout().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		})),
		Err(err) => HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		})),
	}
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IngestLogsBody {
	#[serde(default)]
	client_id: Option<u32>,
	#[serde(default)]
	role: String,
	#[serde(default)]
	clear: bool,
	#[serde(default)]
	entries: Vec<crate::core::PlaytestLogEntry>,
}

#[post("/logs/ingest")]
pub async fn ingest_playtest_logs(
	http_request: HttpRequest,
	body: web::Json<IngestLogsBody>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let core = match router.resolve(&http_request, body.client_id, None, None) {
		Ok(core) => core,
		Err(err) => return HttpResponse::NotFound().json(serde_json::json!({ "ok": false, "error": err })),
	};

	if let Some(cid) = body.client_id {
		core.queue().touch(cid);
	}

	let role = if body.role.is_empty() {
		"playtest"
	} else {
		body.role.as_str()
	};
	let count = body.entries.len();
	if role == "client" && count > 0 {
		core.set_client_relay_ready(true);
	}
	core.record_playtest_logs(role, body.entries.clone(), body.clear);
	HttpResponse::Ok().json(serde_json::json!({ "ok": true, "ingested": count }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BatchSyncFilesBody {
	files: Vec<PathBuf>,
	#[serde(default = "default_direction")]
	direction: String,
	#[serde(default)]
	force: bool,
	#[serde(default = "default_true")]
	fail_on_remote_drift: bool,
	#[serde(default)]
	force_overwrite: bool,
	#[serde(default = "default_true")]
	validate: bool,
	#[serde(default = "default_timeout_ms")]
	timeout_ms: u64,
}

#[post("/sync-files")]
pub async fn studio_sync_files(
	http_request: HttpRequest,
	body: web::Json<BatchSyncFilesBody>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let require_write_binding =
		body.direction.eq_ignore_ascii_case("push") || body.direction.eq_ignore_ascii_case("auto");
	let core = match router.resolve_for_project_sync(&http_request, None, require_write_binding) {
		Ok(core) => core,
		Err((status, code, err)) => {
			return HttpResponse::build(status).json(serde_json::json!({
				"ok": false,
				"errorCode": code,
				"error": err,
			}));
		}
	};

	if core.is_in_play_mode() {
		return HttpResponse::Conflict().json(serde_json::json!({
			"ok": false,
			"errorCode": "IN_PLAY_MODE",
			"error": "Cannot sync files while Studio is in Playtest mode",
		}));
	}

	if !core.queue().has_client_with_role("edit") {
		return HttpResponse::ServiceUnavailable().json(serde_json::json!({
			"ok": false,
			"errorCode": "STUDIO_NOT_CONNECTED",
			"error": "No Studio editor connected",
		}));
	}

	if let Err((code, reason)) = core.check_write_place_binding() {
		return HttpResponse::Conflict().json(serde_json::json!({
			"ok": false,
			"errorCode": code,
			"error": reason,
		}));
	}

	if body.files.is_empty() {
		return HttpResponse::BadRequest().json(serde_json::json!({
			"ok": false,
			"error": "No files provided",
		}));
	}

	let workspace_dir = core.project().workspace_dir.clone();
	let timeout = Duration::from_millis(body.timeout_ms.clamp(500, 120_000));
	let mut merged = Changes::new();
	let mut results = Vec::with_capacity(body.files.len());
	let mut validation_errors: Vec<SyntaxIssue> = Vec::new();
	let mut rescanned = false;
	let mut rescan_additions: Vec<crate::core::snapshot::AddedSnapshot> = Vec::new();
	let mut synced = 0usize;
	let mut failed = 0usize;

	let mut recent_errors: Vec<Value> = Vec::new();
	let mut acknowledged = true;

	struct PendingPushFile {
		label: String,
		instance_id: rbx_dom_weak::types::Ref,
		disk_content: String,
		added_via_rescan: Option<crate::core::snapshot::AddedSnapshot>,
	}
	let mut pending_pushes: Vec<PendingPushFile> = Vec::new();
	let mut push_verify_entries: Vec<crate::server::VerifySyncEntry> = Vec::new();

	for raw in &body.files {
		let full_path = if raw.is_absolute() {
			raw.clone()
		} else {
			workspace_dir.join(raw)
		};
		let label = raw.to_string_lossy().replace('\\', "/");

		let effective_dir = if body.direction == "auto" {
			if full_path.exists() {
				"push"
			} else {
				"pull"
			}
		} else {
			body.direction.as_str()
		};

		if effective_dir == "pull" {
			let Some(id) = core.find_ref_for_path(&full_path) else {
				failed += 1;
				results.push(serde_json::json!({ "file": label, "ok": false, "error": "Not mapped in project tree" }));
				continue;
			};
			let (inspect_id, inspect_rx) = core.rpc().register();
			if core
				.queue()
				.push_to_role(
					InspectFileRequest {
						request_id: inspect_id.clone(),
						instance_id: id,
					},
					"edit",
				)
				.is_err()
			{
				core.rpc().cancel(&inspect_id);
				failed += 1;
				results.push(serde_json::json!({ "file": label, "ok": false, "error": "Queue error" }));
				continue;
			}
			let rpc = core.rpc();
			let id_clone = inspect_id.clone();
			match web::block(move || rpc.wait_json(&id_clone, inspect_rx, timeout)).await {
				Ok(Ok(val)) => {
					if let Some(src) = val.get("source").and_then(Value::as_str) {
						let tmp = full_path.with_extension("polaris-tmp");
						if fs::write(&tmp, src.as_bytes())
							.and_then(|_| fs::rename(&tmp, &full_path))
							.is_ok()
						{
							{
								let mut tree = core.tree();
								if let Some(inst) = tree.get_instance_mut(id) {
									if util::is_script(&inst.class) {
										inst.properties.insert(ustr("Source"), Variant::String(src.to_owned()));
									}
								}
							}
							synced += 1;
							results.push(serde_json::json!({ "file": label, "ok": true, "direction": "pull" }));
						} else {
							let _ = fs::remove_file(&tmp);
							failed += 1;
							results.push(serde_json::json!({ "file": label, "ok": false, "error": "Write failed" }));
						}
					} else {
						failed += 1;
						results.push(serde_json::json!({ "file": label, "ok": false, "error": "No Source in Studio" }));
					}
				}
				_ => {
					failed += 1;
					results.push(serde_json::json!({ "file": label, "ok": false, "error": "Studio inspect timeout" }));
				}
			}
			continue;
		}

		// Push path (Phase 1: validate & collect without mutating Studio or Tree)
		let disk_content = match fs::read_to_string(&full_path) {
			Ok(c) => c,
			Err(err) => {
				failed += 1;
				results.push(serde_json::json!({ "file": label, "ok": false, "error": format!("Read error: {err}") }));
				continue;
			}
		};

		if body.validate {
			let ext = full_path.extension().and_then(|e| e.to_str()).unwrap_or("");
			if ext == "luau" || ext == "lua" {
				let issues = luau_check::validate_luau(&disk_content, Some(&label));
				if !issues.is_empty() {
					validation_errors.extend(issues);
					failed += 1;
					results.push(serde_json::json!({ "file": label, "ok": false, "error": "Luau syntax error" }));
					continue;
				}
			}
		}

		let mut maybe_id = core.find_ref_for_path(&full_path);
		if maybe_id.is_none() && !rescanned {
			rescanned = true;
			// Only keep additions relevant to requested files; never leak unrelated dirty edits/removals
			if let Ok((rescan_changes, _)) = core.rescan_disk(Some(false), false) {
				rescan_additions = rescan_changes.additions;
			}
			maybe_id = core.find_ref_for_path(&full_path);
		}

		let Some(instance_id) = maybe_id else {
			failed += 1;
			results.push(serde_json::json!({ "file": label, "ok": false, "error": "Not mapped in project tree" }));
			continue;
		};

		let mut added_snap = None;
		if !rescan_additions.is_empty() {
			let mut i = 0;
			while i < rescan_additions.len() {
				if snapshot_contains_id(&rescan_additions[i], instance_id) {
					added_snap = Some(rescan_additions.remove(i));
					break;
				} else {
					i += 1;
				}
			}
		}

		if core.is_script_ref(instance_id) {
			let rel_file = baseline::normalize_script_path(
				&full_path
					.strip_prefix(&workspace_dir)
					.unwrap_or(&full_path)
					.to_string_lossy(),
			);
			let inst_path = core.instance_path_for_ref(instance_id).unwrap_or_else(|| rel_file.clone());
			push_verify_entries.push(crate::server::VerifySyncEntry {
				id: instance_id,
				file: rel_file,
				path: inst_path,
				disk_hash: hash::sha256_source(&disk_content),
			});
		}

		pending_pushes.push(PendingPushFile {
			label,
			instance_id,
			disk_content,
			added_via_rescan: added_snap,
		});
	}

	if !validation_errors.is_empty() {
		return HttpResponse::BadRequest().json(serde_json::json!({
			"ok": false,
			"errorCode": "LUAU_SYNTAX_ERROR",
			"synced": 0,
			"failed": failed,
			"validationErrors": validation_errors,
			"results": results,
		}));
	}

	// Phase 2: Remote Studio drift guard (default ON; opt-out ONLY via `forceOverwrite: true` or `failOnRemoteDrift: false`).
	// Fails CLOSED if Studio cannot confirm live SHA-256 or if any script drifted since baseline.
	let enforce_drift_guard = body.fail_on_remote_drift && !body.force_overwrite;
	if enforce_drift_guard && !push_verify_entries.is_empty() {
		let (req_id, rx) = core.rpc().register();
		let _ = core.queue().push_to_role(
			VerifySyncRequest {
				request_id: req_id.clone(),
				scripts: push_verify_entries.clone(),
				validate: false,
			},
			"edit",
		);
		let rpc = core.rpc();
		let id_clone = req_id.clone();
		let pre_val = web::block(move || rpc.wait_json(&id_clone, rx, timeout))
			.await
			.ok()
			.and_then(Result::ok);

		let Some(ref val) = pre_val else {
			return HttpResponse::ServiceUnavailable().json(serde_json::json!({
				"ok": false,
				"errorCode": "REMOTE_DRIFT_CHECK_FAILED",
				"acknowledged": false,
				"drift": true,
				"synced": 0,
				"failed": pending_pushes.len() + failed,
				"error": "Could not verify live Studio SHA-256 before batch sync-files; aborted without mutating Studio to prevent overwrites. Retry or pass `forceOverwrite: true`.",
				"results": results,
			}));
		};

		let pre_mism = parse_mismatched(val);
		let baseline_opt = core.load_baseline();
		let drifted = evaluate_script_drift_against_baseline(
			&push_verify_entries,
			&[],
			&pre_mism,
			baseline_opt.as_ref(),
		);
		if !drifted.is_empty() {
			let count = drifted.len();
			return HttpResponse::Conflict().json(serde_json::json!({
				"ok": false,
				"errorCode": "REMOTE_STUDIO_DRIFT",
				"acknowledged": true,
				"drift": true,
				"synced": 0,
				"failed": count + failed,
				"driftedScripts": drifted,
				"mismatched": pre_mism,
				"error": format!(
					"Remote Studio drift detected on {count} script(s); batch sync-files aborted without mutating Studio. Run `polaris pull` first or pass `forceOverwrite: true`."
				),
				"results": results,
			}));
		}
	}

	// Phase 3: Build Changes only after drift guard passed
	for item in pending_pushes {
		if let Some(snap) = item.added_via_rescan {
			merged.additions.push(snap);
		} else {
			let file_changes = {
				let mut tree = core.tree();
				let mut ch = read::process_changes(item.instance_id, &mut tree, &core.vfs()).unwrap_or_else(Changes::new);
				if ch.is_empty() || body.force {
					if let Some(inst) = tree.get_instance_mut(item.instance_id) {
						if util::is_script(&inst.class) {
							inst.properties
								.insert(ustr("Source"), Variant::String(item.disk_content.clone()));
							let mut upd = UpdatedSnapshot::new(item.instance_id);
							upd.properties = Some(inst.properties.clone());
							ch.update(upd);
						}
					}
				}
				ch
			};
			merged.extend(file_changes);
		}
		synced += 1;
		results.push(serde_json::json!({ "file": item.label, "ok": true, "direction": "push" }));
	}

	if !merged.is_empty() {
		if body.validate {
			let scripts = core.collect_changes_scripts(&merged);
			if !scripts.is_empty() {
				let (req_id, rx) = core.rpc().register();
				let _ = core.queue().push_to_role(
					CompileCheckRequest {
						request_id: req_id.clone(),
						scripts,
					},
					"edit",
				);
				let rpc = core.rpc();
				let id_clone = req_id.clone();
				if let Ok(Ok(val)) = web::block(move || rpc.wait_json(&id_clone, rx, timeout)).await {
					let compile_errors = parse_compile_errors(&val);
					if !compile_errors.is_empty() {
						return HttpResponse::BadRequest().json(serde_json::json!({
							"ok": false,
							"errorCode": "LUAU_COMPILE_ERROR",
							"synced": 0,
							"failed": body.files.len(),
							"compileErrors": compile_errors,
						}));
					}
				}
			}
		}

		if let Err(err) = core.queue().push_to_role(SyncChanges(merged), "edit") {
			return HttpResponse::InternalServerError().json(serde_json::json!({
				"ok": false,
				"acknowledged": false,
				"error": err.to_string(),
			}));
		}
		let (ack_id, ack_rx) = core.rpc().register();
		let _ = core.queue().push_to_role(
			SyncAckRequest {
				request_id: ack_id.clone(),
			},
			"edit",
		);
		let rpc = core.rpc();
		let ack_clone = ack_id.clone();
		let sync_since_ts = Some(now_unix_secs().saturating_sub(2));
		match web::block(move || rpc.wait_json(&ack_clone, ack_rx, timeout)).await {
			Ok(Ok(val)) => {
				acknowledged = val.get("acknowledged").and_then(Value::as_bool).unwrap_or(true);
				recent_errors = parse_recent_errors(&val, sync_since_ts);
			}
			_ => {
				return HttpResponse::GatewayTimeout().json(serde_json::json!({
					"ok": false,
					"errorCode": "STUDIO_ACK_TIMEOUT",
					"acknowledged": false,
					"synced": synced,
					"failed": failed,
					"error": "Studio did not acknowledge batch sync within timeout",
					"results": results,
				}));
			}
		}
	}

	if failed == 0 && acknowledged && synced > 0 {
		let entries: Vec<(String, Option<String>, String)> = core
			.collect_script_hashes()
			.into_iter()
			.filter(|e| {
				let norm = baseline::normalize_script_path(&e.file);
				results.iter().any(|r| {
					r.get("ok").and_then(Value::as_bool) == Some(true)
						&& r.get("file")
							.and_then(Value::as_str)
							.is_some_and(|f| baseline::normalize_script_path(f) == norm)
				})
			})
			.map(|e| (e.file, Some(e.path), e.disk_hash))
			.collect();
		let _ = core.update_baseline_entries("studio-sync-files", &entries, &[]);
	}

	let mut out = serde_json::Map::new();
	out.insert("ok".into(), serde_json::json!(failed == 0 && acknowledged));
	out.insert("acknowledged".into(), serde_json::json!(acknowledged));
	out.insert("synced".into(), serde_json::json!(synced));
	if failed > 0 {
		out.insert("failed".into(), serde_json::json!(failed));
	}
	if !recent_errors.is_empty() {
		out.insert("recentErrors".into(), serde_json::json!(recent_errors));
	}
	out.insert("results".into(), serde_json::json!(results));
	HttpResponse::Ok().json(Value::Object(out))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchBody {
	#[serde(default)]
	query: Option<String>,
	#[serde(default = "default_game_path")]
	path: String,
	#[serde(default)]
	class_filter: Option<Vec<String>>,
	#[serde(default)]
	tag: Option<String>,
	#[serde(default)]
	in_source: bool,
	#[serde(default)]
	case_sensitive: bool,
	#[serde(default = "default_search_limit")]
	max_results: usize,
	#[serde(default = "default_push_mode")]
	mode: String,
	#[serde(default = "default_timeout_ms")]
	timeout_ms: u64,
}

fn default_search_limit() -> usize {
	30
}

#[post("/search")]
pub async fn studio_search(
	http_request: HttpRequest,
	body: web::Json<SearchBody>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let core = match router.resolve(&http_request, None, None, None) {
		Ok(core) => core,
		Err(err) => return HttpResponse::NotFound().json(serde_json::json!({ "ok": false, "error": err })),
	};

	let role = match body.mode.as_str() {
		"edit" | "server" | "client" => body.mode.as_str(),
		other => {
			return HttpResponse::BadRequest().json(serde_json::json!({
				"ok": false,
				"errorCode": "INVALID_MODE",
				"error": format!("Invalid mode '{other}'"),
			}));
		}
	};

	if !core.queue().has_client_with_role(role) {
		return HttpResponse::ServiceUnavailable().json(serde_json::json!({
			"ok": false,
			"errorCode": "STUDIO_NOT_CONNECTED",
			"error": format!("No Studio client connected with role '{role}'"),
		}));
	}

	let (request_id, rx) = core.rpc().register();
	if let Err(err) = core.queue().push_to_role(
		SearchRequest {
			request_id: request_id.clone(),
			query: body.query.clone(),
			path: body.path.clone(),
			class_filter: body.class_filter.clone(),
			tag: body.tag.clone(),
			in_source: body.in_source,
			case_sensitive: body.case_sensitive,
			max_results: body.max_results.clamp(1, 150),
		},
		role,
	) {
		core.rpc().cancel(&request_id);
		return HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		}));
	}

	let rpc = core.rpc();
	let timeout = Duration::from_millis(body.timeout_ms.clamp(500, 60_000));
	let id_clone = request_id.clone();

	match web::block(move || rpc.wait_json(&id_clone, rx, timeout)).await {
		Ok(Ok(value)) => HttpResponse::Ok().json(value),
		Ok(Err(err)) => HttpResponse::GatewayTimeout().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		})),
		Err(err) => HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		})),
	}
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetPropsBody {
	#[serde(default)]
	path: String,
	#[serde(default)]
	properties: Option<serde_json::Map<String, Value>>,
	#[serde(default)]
	attributes: Option<serde_json::Map<String, Value>>,
	#[serde(default)]
	tags_add: Option<Vec<String>>,
	#[serde(default)]
	tags_remove: Option<Vec<String>>,
	#[serde(default)]
	ops: Option<Vec<Value>>,
	#[serde(default = "default_push_mode")]
	mode: String,
	#[serde(default = "default_timeout_ms")]
	timeout_ms: u64,
}

fn sanitize_null_attributes(map: &mut serde_json::Map<String, Value>) {
	for val in map.values_mut() {
		if val.is_null() {
			*val = Value::String(String::from("__NIL__"));
		}
	}
}

#[post("/set-props")]
pub async fn studio_set_props(
	http_request: HttpRequest,
	body: web::Json<SetPropsBody>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let core = match router.resolve(&http_request, None, None, None) {
		Ok(core) => core,
		Err(err) => return HttpResponse::NotFound().json(serde_json::json!({ "ok": false, "error": err })),
	};

	let role = match body.mode.as_str() {
		"edit" | "server" | "client" => body.mode.as_str(),
		other => {
			return HttpResponse::BadRequest().json(serde_json::json!({
				"ok": false,
				"errorCode": "INVALID_MODE",
				"error": format!("Invalid mode '{other}'"),
			}));
		}
	};

	if body.path.is_empty() && body.ops.as_ref().is_none_or(Vec::is_empty) {
		return HttpResponse::BadRequest().json(serde_json::json!({
			"ok": false,
			"error": "Provide either 'path' or a non-empty 'ops' array",
		}));
	}

	if role == "edit" && core.is_in_play_mode() {
		return HttpResponse::Conflict().json(serde_json::json!({
			"ok": false,
			"errorCode": "IN_PLAY_MODE",
			"error": "Cannot mutate Edit DataModel properties while Studio is in Playtest mode",
		}));
	}

	if !core.queue().has_client_with_role(role) {
		return HttpResponse::ServiceUnavailable().json(serde_json::json!({
			"ok": false,
			"errorCode": "STUDIO_NOT_CONNECTED",
			"error": format!("No Studio client connected with role '{role}'"),
		}));
	}

	// Convert explicit JSON `null` attribute values to sentinel "__NIL__" so MessagePack/Luau deletes them
	let attributes = body.attributes.clone().map(|mut map| {
		sanitize_null_attributes(&mut map);
		map
	});
	let ops = body.ops.clone().map(|mut list| {
		for item in &mut list {
			if let Some(attrs) = item.get_mut("attributes").and_then(Value::as_object_mut) {
				sanitize_null_attributes(attrs);
			}
		}
		list
	});

	let (request_id, rx) = core.rpc().register();
	if let Err(err) = core.queue().push_to_role(
		SetPropsRequest {
			request_id: request_id.clone(),
			path: body.path.clone(),
			properties: body.properties.clone(),
			attributes,
			tags_add: body.tags_add.clone(),
			tags_remove: body.tags_remove.clone(),
			ops,
		},
		role,
	) {
		core.rpc().cancel(&request_id);
		return HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		}));
	}

	let rpc = core.rpc();
	let timeout = Duration::from_millis(body.timeout_ms.clamp(500, 60_000));
	let id_clone = request_id.clone();

	match web::block(move || rpc.wait_json(&id_clone, rx, timeout)).await {
		Ok(Ok(value)) => HttpResponse::Ok().json(value),
		Ok(Err(err)) => HttpResponse::GatewayTimeout().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		})),
		Err(err) => HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		})),
	}
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectMapQuery {
	#[serde(default = "default_true")]
	scripts_only: bool,
	#[serde(default)]
	filter: Option<String>,
	#[serde(default = "default_map_limit")]
	max_entries: usize,
	#[serde(default)]
	compact: bool,
}

fn default_map_limit() -> usize {
	200
}

#[actix_web::get("/project-map")]
pub async fn studio_project_map(
	http_request: HttpRequest,
	query: web::Query<ProjectMapQuery>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let core = match router.resolve(&http_request, None, None, None) {
		Ok(core) => core,
		Err(err) => return HttpResponse::NotFound().json(serde_json::json!({ "ok": false, "error": err })),
	};

	let entries = core.collect_project_map(
		query.scripts_only,
		query.filter.as_deref(),
		query.max_entries.clamp(1, 1000),
		query.compact,
	);
	HttpResponse::Ok().json(entries)
}

#[actix_web::get("/check")]
pub async fn studio_check(
	http_request: HttpRequest,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let core = match router.resolve(&http_request, None, None, None) {
		Ok(core) => core,
		Err(err) => return HttpResponse::NotFound().json(serde_json::json!({ "ok": false, "error": err })),
	};

	let issues = core.validate_project_luau();
	let warnings = core.lint_project_luau();
	core.set_validation_errors(issues.clone());

	let mut out = serde_json::Map::new();
	out.insert("ok".into(), serde_json::json!(issues.is_empty()));
	out.insert("issueCount".into(), serde_json::json!(issues.len()));
	out.insert("issues".into(), serde_json::json!(issues));
	if !warnings.is_empty() {
		out.insert("warnings".into(), serde_json::json!(warnings));
	}
	HttpResponse::Ok().json(Value::Object(out))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DiagnoseBody {
	#[serde(default = "default_diagnose_scope")]
	scope: String,
	#[serde(default)]
	path: Option<String>,
	#[serde(default = "default_max_issues")]
	max_issues: usize,
	#[serde(default = "default_push_mode")]
	mode: String,
	#[serde(default = "default_timeout_ms")]
	timeout_ms: u64,
}

fn default_diagnose_scope() -> String {
	String::from("all")
}

fn default_max_issues() -> usize {
	25
}

#[post("/diagnose")]
pub async fn studio_diagnose(
	http_request: HttpRequest,
	body: web::Json<DiagnoseBody>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let core = match router.resolve(&http_request, None, None, None) {
		Ok(core) => core,
		Err(err) => return HttpResponse::NotFound().json(serde_json::json!({ "ok": false, "error": err })),
	};

	let scope = body.scope.to_ascii_lowercase();
	let max_issues = body.max_issues.clamp(1, 100);

	// Fast offline playtest summary even if Playtest has stopped
	if scope == "playtest" {
		let pt = core.query_playtest_logs("warn", max_issues, None, None, false);
		return HttpResponse::Ok().json(serde_json::json!({
			"ok": true,
			"scope": "playtest",
			"daemon": {
				"projectName": core.name(),
				"liveOnly": core.live_only(),
				"studioMode": core.studio_mode(),
				"placeId": core.place(),
			},
			"lastPlaytest": pt,
		}));
	}

	let role = match body.mode.as_str() {
		"edit" | "server" | "client" => body.mode.as_str(),
		other => {
			return HttpResponse::BadRequest().json(serde_json::json!({
				"ok": false,
				"errorCode": "INVALID_MODE",
				"error": format!("Invalid mode '{other}'"),
			}));
		}
	};

	if !core.queue().has_client_with_role(role) {
		return HttpResponse::ServiceUnavailable().json(serde_json::json!({
			"ok": false,
			"errorCode": "STUDIO_NOT_CONNECTED",
			"error": format!("No Studio client connected with role '{role}'"),
		}));
	}

	let (request_id, rx) = core.rpc().register();
	if let Err(err) = core.queue().push_to_role(
		DiagnoseRequest {
			request_id: request_id.clone(),
			scope: scope.clone(),
			path: body.path.clone(),
			max_issues,
		},
		role,
	) {
		core.rpc().cancel(&request_id);
		return HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		}));
	}

	let rpc = core.rpc();
	let timeout = Duration::from_millis(body.timeout_ms.clamp(1000, 60_000));
	let id_clone = request_id.clone();

	match web::block(move || rpc.wait_json(&id_clone, rx, timeout)).await {
		Ok(Ok(mut value)) => {
			core.enrich_log_value(&mut value);
			if let Some(obj) = value.as_object_mut() {
				obj.insert(
					"daemon".into(),
					serde_json::json!({
						"projectName": core.name(),
						"liveOnly": core.live_only(),
						"scriptsOnly": core.scripts_only(),
						"studioMode": core.studio_mode(),
						"teamCreate": core.team_create(),
						"pendingPlaytestChanges": core.pending_playtest_changes(),
					}),
				);
				if !core.live_only() && (scope == "all" || scope == "health") {
					let syntax = core.validate_project_luau();
					let lint = core.lint_project_luau();
					core.set_validation_errors(syntax.clone());
					let syn_sample: Vec<_> = syntax.iter().take(10).cloned().collect();
					let lint_sample: Vec<_> = lint.iter().take(10).cloned().collect();
					obj.insert(
						"check".into(),
						serde_json::json!({
							"syntaxCount": syntax.len(),
							"lintCount": lint.len(),
							"issues": syn_sample,
							"warnings": lint_sample,
						}),
					);
				}
				if core.has_playtest_logs() && (scope == "all" || scope == "health") {
					obj.insert(
						"lastPlaytest".into(),
						core.query_playtest_logs("warn", 8, None, None, false),
					);
				}
			}
			// Record full post-pull script SHA-256 baseline on successful non-dry-run pull
			if value.get("ok").and_then(Value::as_bool) == Some(true) {
				let _ = core.record_baseline_from_tree("pull");
			}

			HttpResponse::Ok().json(value)
		}
		Ok(Err(err)) => HttpResponse::GatewayTimeout().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		})),
		Err(err) => HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		})),
	}
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BatchQueryBody {
	queries: Vec<Value>,
	#[serde(default = "default_push_mode")]
	mode: String,
	#[serde(default = "default_timeout_ms")]
	timeout_ms: u64,
}

#[post("/batch")]
pub async fn studio_batch(
	http_request: HttpRequest,
	body: web::Json<BatchQueryBody>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let core = match router.resolve(&http_request, None, None, None) {
		Ok(core) => core,
		Err(err) => return HttpResponse::NotFound().json(serde_json::json!({ "ok": false, "error": err })),
	};

	if body.queries.is_empty() || body.queries.len() > 10 {
		return HttpResponse::BadRequest().json(serde_json::json!({
			"ok": false,
			"error": "Provide between 1 and 10 queries in 'queries'",
		}));
	}

	let default_role = match body.mode.as_str() {
		"edit" | "server" | "client" => body.mode.as_str(),
		other => {
			return HttpResponse::BadRequest().json(serde_json::json!({
				"ok": false,
				"errorCode": "INVALID_MODE",
				"error": format!("Invalid mode '{other}'"),
			}));
		}
	};

	enum Slot {
		Immediate(Value),
		Pending(String, crossbeam_channel::Receiver<Value>),
	}

	let mut slots: Vec<(String, Slot)> = Vec::with_capacity(body.queries.len());
	for q in &body.queries {
		let kind = q
			.get("kind")
			.or_else(|| q.get("op"))
			.and_then(Value::as_str)
			.unwrap_or("")
			.to_ascii_lowercase();
		let q_mode = q.get("mode").and_then(Value::as_str).unwrap_or(default_role);

		if kind == "logs" && (q_mode.eq_ignore_ascii_case("lastPlaytest") || q_mode.eq_ignore_ascii_case("playtest")) {
			let level = q.get("level").and_then(Value::as_str).unwrap_or("warn");
			let limit = q.get("limit").and_then(Value::as_u64).unwrap_or(30) as usize;
			let contains = q.get("contains").and_then(Value::as_str);
			let clear = q.get("clear").and_then(Value::as_bool).unwrap_or(false);
			slots.push((
				kind,
				Slot::Immediate(core.query_playtest_logs(level, limit, contains, None, clear)),
			));
			continue;
		}

		if !core.queue().has_client_with_role(q_mode) {
			slots.push((
				kind,
				Slot::Immediate(serde_json::json!({
					"ok": false,
					"errorCode": "STUDIO_NOT_CONNECTED",
					"error": format!("No Studio client connected with role '{q_mode}'"),
				})),
			));
			continue;
		}

		let (req_id, rx) = core.rpc().register();
		let push_res = match kind.as_str() {
			"tree" => core.queue().push_to_role(
				TreeRequest {
					request_id: req_id.clone(),
					path: q.get("path").and_then(Value::as_str).unwrap_or("game").to_owned(),
					depth: (q.get("depth").and_then(Value::as_u64).unwrap_or(2) as usize).clamp(0, 6),
					class_filter: q
						.get("classFilter")
						.and_then(Value::as_array)
						.map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()),
					max_nodes: (q.get("maxNodes").and_then(Value::as_u64).unwrap_or(60) as usize).clamp(1, 250),
					max_children: q
						.get("maxChildren")
						.and_then(Value::as_u64)
						.map(|v| (v as usize).clamp(4, 100)),
					scripts_only: q.get("scriptsOnly").and_then(Value::as_bool).unwrap_or(false),
					bounds: q.get("bounds").and_then(Value::as_bool).unwrap_or(false),
				},
				q_mode,
			),
			"inspect" => core.queue().push_to_role(
				InspectInstanceRequest {
					request_id: req_id.clone(),
					path: q.get("path").and_then(Value::as_str).unwrap_or("").to_owned(),
					paths: q
						.get("paths")
						.and_then(Value::as_array)
						.map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()),
					properties: q
						.get("properties")
						.and_then(Value::as_array)
						.map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()),
					include_source: q.get("includeSource").and_then(Value::as_bool).unwrap_or(false)
						|| q.get("aroundLine").is_some(),
					include_children: q.get("includeChildren").and_then(Value::as_bool).unwrap_or(false),
					start_line: q.get("startLine").and_then(Value::as_u64).map(|v| v as usize),
					end_line: q.get("endLine").and_then(Value::as_u64).map(|v| v as usize),
					around_line: q.get("aroundLine").and_then(Value::as_u64).map(|v| v as usize),
					context_lines: q.get("contextLines").and_then(Value::as_u64).map(|v| v as usize),
				},
				q_mode,
			),
			"logs" => core.queue().push_to_role(
				GetLogsRequest {
					request_id: req_id.clone(),
					level: q.get("level").and_then(Value::as_str).unwrap_or("warn").to_owned(),
					limit: (q.get("limit").and_then(Value::as_u64).unwrap_or(30) as usize).clamp(1, 200),
					contains: q.get("contains").and_then(Value::as_str).map(str::to_owned),
					clear: q.get("clear").and_then(Value::as_bool).unwrap_or(false),
					since_ts: q.get("sinceTs").and_then(Value::as_u64),
					include_history: q.get("includeHistory").and_then(Value::as_bool).unwrap_or(false),
				},
				q_mode,
			),
			"search" => core.queue().push_to_role(
				SearchRequest {
					request_id: req_id.clone(),
					query: q.get("query").and_then(Value::as_str).map(str::to_owned),
					path: q.get("path").and_then(Value::as_str).unwrap_or("game").to_owned(),
					class_filter: q
						.get("classFilter")
						.and_then(Value::as_array)
						.map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()),
					tag: q.get("tag").and_then(Value::as_str).map(str::to_owned),
					in_source: q.get("inSource").and_then(Value::as_bool).unwrap_or(false),
					case_sensitive: q.get("caseSensitive").and_then(Value::as_bool).unwrap_or(false),
					max_results: (q.get("maxResults").and_then(Value::as_u64).unwrap_or(30) as usize).clamp(1, 150),
				},
				q_mode,
			),
			"diagnose" => core.queue().push_to_role(
				DiagnoseRequest {
					request_id: req_id.clone(),
					scope: q.get("scope").and_then(Value::as_str).unwrap_or("health").to_owned(),
					path: q.get("path").and_then(Value::as_str).map(str::to_owned),
					max_issues: (q.get("maxIssues").and_then(Value::as_u64).unwrap_or(20) as usize).clamp(1, 100),
				},
				q_mode,
			),
			other => {
				let bad_kind = other.to_owned();
				core.rpc().cancel(&req_id);
				slots.push((
					kind,
					Slot::Immediate(serde_json::json!({
						"ok": false,
						"error": format!("Unsupported batch query kind '{bad_kind}' (use tree, inspect, logs, search, diagnose)"),
					})),
				));
				continue;
			}
		};

		match push_res {
			Ok(true) => slots.push((kind, Slot::Pending(req_id, rx))),
			Ok(false) => {
				core.rpc().cancel(&req_id);
				slots.push((
					kind,
					Slot::Immediate(serde_json::json!({
						"ok": false,
						"errorCode": "STUDIO_NOT_CONNECTED",
						"error": format!("No Studio client available for '{q_mode}'"),
					})),
				));
			}
			Err(err) => {
				core.rpc().cancel(&req_id);
				slots.push((
					kind,
					Slot::Immediate(serde_json::json!({ "ok": false, "error": err.to_string() })),
				));
			}
		}
	}

	let rpc = core.rpc();
	let core_clone = core.clone();
	let timeout = Duration::from_millis(body.timeout_ms.clamp(1000, 60_000));

	let results: Vec<Value> = match web::block(move || {
		std::thread::scope(|s| {
			let handles: Vec<_> = slots
				.into_iter()
				.map(|(kind, slot)| {
					let rpc_ref = &rpc;
					let core_ref = &core_clone;
					s.spawn(move || {
						let mut val = match slot {
							Slot::Immediate(v) => v,
							Slot::Pending(id, rx) => match rpc_ref.wait_json(&id, rx, timeout) {
								Ok(v) => v,
								Err(err) => serde_json::json!({ "ok": false, "error": err.to_string() }),
							},
						};
						core_ref.enrich_log_value(&mut val);
						serde_json::json!({ "kind": kind, "data": val })
					})
				})
				.collect();
			handles
				.into_iter()
				.map(|h| {
					h.join()
						.unwrap_or_else(|_| serde_json::json!({ "ok": false, "error": "Worker panicked" }))
				})
				.collect::<Vec<_>>()
		})
	})
	.await
	{
		Ok(res) => res,
		Err(err) => {
			return HttpResponse::InternalServerError().json(serde_json::json!({
				"ok": false,
				"error": err.to_string(),
			}));
		}
	};

	let failed = results
		.iter()
		.filter(|r| {
			!r.get("data")
				.and_then(|d| d.get("ok"))
				.and_then(Value::as_bool)
				.unwrap_or(false)
		})
		.count();

	HttpResponse::Ok().json(serde_json::json!({
		"ok": failed == 0,
		"count": results.len(),
		"failed": failed,
		"results": results,
	}))
}

fn default_void_y() -> f64 {
	-50.0
}

fn default_wait_char_sec() -> f64 {
	2.5
}

fn default_resolve_max_instances() -> usize {
	20_000
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SmokeProbeBody {
	#[serde(default = "default_void_y")]
	void_y: f64,
	#[serde(default)]
	check_ui: bool,
	#[serde(default = "default_wait_char_sec")]
	wait_character_sec: f64,
	#[serde(default = "default_true")]
	collect_logs: bool,
	#[serde(default)]
	since_ts: Option<u64>,
	#[serde(default = "default_push_mode")]
	mode: String,
	#[serde(default = "default_timeout_ms")]
	timeout_ms: u64,
}

#[post("/smoke-probe")]
pub async fn studio_smoke_probe(
	http_request: HttpRequest,
	body: web::Json<SmokeProbeBody>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let core = match router.resolve(&http_request, None, None, None) {
		Ok(core) => core,
		Err(err) => return HttpResponse::NotFound().json(serde_json::json!({ "ok": false, "error": err })),
	};

	let requested_role = match body.mode.as_str() {
		"edit" | "server" | "client" => body.mode.as_str(),
		other => {
			return HttpResponse::BadRequest().json(serde_json::json!({
				"ok": false,
				"errorCode": "INVALID_MODE",
				"error": format!("Invalid mode '{other}'"),
			}));
		}
	};

	// In Roblox Studio Play Solo, HttpService is blocked in the Client DM;
	// route "client" smoke probes seamlessly through the Server bridge's PlaytestClientRelay.
	let role = if requested_role == "client"
		&& !core.queue().has_client_with_role("client")
		&& core.queue().has_client_with_role("server")
	{
		"server"
	} else {
		requested_role
	};

	if !core.queue().has_client_with_role(role) {
		return HttpResponse::ServiceUnavailable().json(serde_json::json!({
			"ok": false,
			"errorCode": "STUDIO_NOT_CONNECTED",
			"error": format!("No Studio client connected with role '{requested_role}'"),
		}));
	}

	let (request_id, rx) = core.rpc().register();
	if let Err(err) = core.queue().push_to_role(
		SmokeProbeRequest {
			request_id: request_id.clone(),
			void_y: body.void_y,
			check_ui: body.check_ui,
			wait_character_sec: body.wait_character_sec.clamp(0.0, 10.0),
			collect_logs: body.collect_logs,
			since_ts: body.since_ts,
		},
		role,
	) {
		core.rpc().cancel(&request_id);
		return HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		}));
	}

	let rpc = core.rpc();
	let timeout = Duration::from_millis(body.timeout_ms.clamp(1000, 60_000));
	let id_clone = request_id.clone();

	match web::block(move || rpc.wait_json(&id_clone, rx, timeout)).await {
		Ok(Ok(mut value)) => {
			core.enrich_log_value(&mut value);
			// Record full post-pull script SHA-256 baseline on successful non-dry-run pull
			if value.get("ok").and_then(Value::as_bool) == Some(true) {
				let _ = core.record_baseline_from_tree("pull");
			}

			HttpResponse::Ok().json(value)
		}
		Ok(Err(err)) => HttpResponse::GatewayTimeout().json(serde_json::json!({
			"ok": false,
			"errorCode": "SMOKE_PROBE_TIMEOUT",
			"error": err.to_string(),
		})),
		Err(err) => HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		})),
	}
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResolveAssetsBody {
	#[serde(default)]
	path: Option<String>,
	#[serde(default)]
	ids: Vec<u64>,
	#[serde(default)]
	fix: bool,
	#[serde(default)]
	check_all: bool,
	#[serde(default = "default_resolve_max_instances")]
	max_instances: usize,
	#[serde(default = "default_push_mode")]
	mode: String,
	#[serde(default = "default_timeout_ms")]
	timeout_ms: u64,
}

#[post("/resolve-assets")]
pub async fn studio_resolve_assets(
	http_request: HttpRequest,
	body: web::Json<ResolveAssetsBody>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let core = match router.resolve(&http_request, None, None, None) {
		Ok(core) => core,
		Err(err) => return HttpResponse::NotFound().json(serde_json::json!({ "ok": false, "error": err })),
	};

	let role = match body.mode.as_str() {
		"edit" | "server" | "client" => body.mode.as_str(),
		other => {
			return HttpResponse::BadRequest().json(serde_json::json!({
				"ok": false,
				"errorCode": "INVALID_MODE",
				"error": format!("Invalid mode '{other}'"),
			}));
		}
	};

	if !core.queue().has_client_with_role(role) {
		return HttpResponse::ServiceUnavailable().json(serde_json::json!({
			"ok": false,
			"errorCode": "STUDIO_NOT_CONNECTED",
			"error": format!("No Studio client connected with role '{role}'"),
		}));
	}

	let (request_id, rx) = core.rpc().register();
	if let Err(err) = core.queue().push_to_role(
		ResolveAssetsRequest {
			request_id: request_id.clone(),
			path: body.path.clone(),
			ids: body.ids.clone(),
			fix: body.fix,
			check_all: body.check_all,
			max_instances: body.max_instances.clamp(100, 100_000),
		},
		role,
	) {
		core.rpc().cancel(&request_id);
		return HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		}));
	}

	let rpc = core.rpc();
	let timeout = Duration::from_millis(body.timeout_ms.clamp(2000, 120_000));
	let id_clone = request_id.clone();

	match web::block(move || rpc.wait_json(&id_clone, rx, timeout)).await {
		Ok(Ok(value)) => HttpResponse::Ok().json(value),
		Ok(Err(err)) => HttpResponse::GatewayTimeout().json(serde_json::json!({
			"ok": false,
			"errorCode": "RESOLVE_ASSETS_TIMEOUT",
			"error": err.to_string(),
		})),
		Err(err) => HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		})),
	}
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InstallMeshBody {
	mesh_id: String,
	#[serde(default)]
	parent: Option<String>,
	#[serde(default)]
	name: Option<String>,
	#[serde(default)]
	position: Option<Vec<f64>>,
	#[serde(default)]
	rotation: Option<Vec<f64>>,
	#[serde(default)]
	size: Option<Vec<f64>>,
	#[serde(default)]
	scale: Option<f64>,
	#[serde(default)]
	anchored: Option<bool>,
	#[serde(default)]
	can_collide: Option<bool>,
	#[serde(default)]
	collision_fidelity: Option<String>,
	#[serde(default)]
	render_fidelity: Option<String>,
	#[serde(default)]
	surface_appearance_template: Option<String>,
	#[serde(default)]
	pbr: Option<serde_json::Value>,
	#[serde(default)]
	placements: Option<Vec<serde_json::Value>>,
	#[serde(default)]
	replace: bool,
	#[serde(default)]
	snap_to_ground: Option<bool>,
	#[serde(default)]
	embed_depth: Option<f64>,
	#[serde(default)]
	max_slope_deg: Option<f64>,
	#[serde(default)]
	align_to_normal: Option<bool>,
	#[serde(default)]
	ground_paths: Option<Vec<String>>,
	#[serde(default)]
	ignore_paths: Option<Vec<String>>,
	#[serde(default)]
	ignore_water: Option<bool>,
	#[serde(default)]
	respect_can_collide: Option<bool>,
	#[serde(default)]
	ray_start_y: Option<f64>,
	#[serde(default)]
	ray_length: Option<f64>,
	#[serde(default)]
	yield_every: Option<usize>,
	#[serde(default = "default_push_mode")]
	mode: String,
	#[serde(default = "default_timeout_ms")]
	timeout_ms: u64,
}

#[post("/install-mesh")]
pub async fn studio_install_mesh(
	http_request: HttpRequest,
	body: web::Json<InstallMeshBody>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let core = match router.resolve(&http_request, None, None, None) {
		Ok(core) => core,
		Err(err) => return HttpResponse::NotFound().json(serde_json::json!({ "ok": false, "error": err })),
	};

	let role = match body.mode.as_str() {
		"edit" | "server" | "client" => body.mode.as_str(),
		other => {
			return HttpResponse::BadRequest().json(serde_json::json!({
				"ok": false,
				"errorCode": "INVALID_MODE",
				"error": format!("Invalid mode '{other}'"),
			}));
		}
	};

	if !core.queue().has_client_with_role(role) {
		return HttpResponse::ServiceUnavailable().json(serde_json::json!({
			"ok": false,
			"errorCode": "STUDIO_NOT_CONNECTED",
			"error": format!("No Studio client connected with role '{role}'"),
		}));
	}

	let (request_id, rx) = core.rpc().register();
	if let Err(err) = core.queue().push_to_role(
		InstallMeshRequest {
			request_id: request_id.clone(),
			mesh_id: body.mesh_id.clone(),
			parent: body.parent.clone(),
			name: body.name.clone(),
			position: body.position.clone(),
			rotation: body.rotation.clone(),
			size: body.size.clone(),
			scale: body.scale,
			anchored: body.anchored,
			can_collide: body.can_collide,
			collision_fidelity: body.collision_fidelity.clone(),
			render_fidelity: body.render_fidelity.clone(),
			surface_appearance_template: body.surface_appearance_template.clone(),
			pbr: body.pbr.clone(),
			placements: body.placements.clone(),
			replace: body.replace,
			snap_to_ground: body.snap_to_ground,
			embed_depth: body.embed_depth,
			max_slope_deg: body.max_slope_deg,
			align_to_normal: body.align_to_normal,
			ground_paths: body.ground_paths.clone(),
			ignore_paths: body.ignore_paths.clone(),
			ignore_water: body.ignore_water,
			respect_can_collide: body.respect_can_collide,
			ray_start_y: body.ray_start_y,
			ray_length: body.ray_length,
			yield_every: body.yield_every,
		},
		role,
	) {
		core.rpc().cancel(&request_id);
		return HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		}));
	}

	let rpc = core.rpc();
	let timeout = Duration::from_millis(body.timeout_ms.clamp(2000, 300_000));
	let id_clone = request_id.clone();

	match web::block(move || rpc.wait_json(&id_clone, rx, timeout)).await {
		Ok(Ok(value)) => HttpResponse::Ok().json(value),
		Ok(Err(err)) => HttpResponse::GatewayTimeout().json(serde_json::json!({
			"ok": false,
			"errorCode": "INSTALL_MESH_TIMEOUT",
			"error": err.to_string(),
		})),
		Err(err) => HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		})),
	}
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RaycastAuditBody {
	#[serde(default)]
	path: Option<String>,
	#[serde(default)]
	min_x: Option<f64>,
	#[serde(default)]
	max_x: Option<f64>,
	#[serde(default)]
	min_z: Option<f64>,
	#[serde(default)]
	max_z: Option<f64>,
	#[serde(default)]
	start_y: Option<f64>,
	#[serde(default)]
	ray_length: Option<f64>,
	#[serde(default)]
	step: Option<f64>,
	#[serde(default)]
	max_samples: Option<usize>,
	#[serde(default)]
	filter_path: Option<String>,
	#[serde(default)]
	ignore_paths: Option<Vec<String>>,
	#[serde(default)]
	ignore_water: bool,
	#[serde(default = "default_push_mode")]
	mode: String,
	#[serde(default = "default_timeout_ms")]
	timeout_ms: u64,
}

#[post("/raycast-audit")]
pub async fn studio_raycast_audit(
	http_request: HttpRequest,
	body: web::Json<RaycastAuditBody>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let core = match router.resolve(&http_request, None, None, None) {
		Ok(core) => core,
		Err(err) => return HttpResponse::NotFound().json(serde_json::json!({ "ok": false, "error": err })),
	};

	let role = match body.mode.as_str() {
		"edit" | "server" | "client" => body.mode.as_str(),
		other => {
			return HttpResponse::BadRequest().json(serde_json::json!({
				"ok": false,
				"errorCode": "INVALID_MODE",
				"error": format!("Invalid mode '{other}'"),
			}));
		}
	};

	if !core.queue().has_client_with_role(role) {
		return HttpResponse::ServiceUnavailable().json(serde_json::json!({
			"ok": false,
			"errorCode": "STUDIO_NOT_CONNECTED",
			"error": format!("No Studio client connected with role '{role}'"),
		}));
	}

	let (request_id, rx) = core.rpc().register();
	if let Err(err) = core.queue().push_to_role(
		RaycastAuditRequest {
			request_id: request_id.clone(),
			path: body.path.clone(),
			min_x: body.min_x,
			max_x: body.max_x,
			min_z: body.min_z,
			max_z: body.max_z,
			start_y: body.start_y,
			ray_length: body.ray_length,
			step: body.step,
			max_samples: body.max_samples,
			filter_path: body.filter_path.clone(),
			ignore_paths: body.ignore_paths.clone(),
			ignore_water: body.ignore_water,
		},
		role,
	) {
		core.rpc().cancel(&request_id);
		return HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		}));
	}

	let rpc = core.rpc();
	let timeout = Duration::from_millis(body.timeout_ms.clamp(2000, 120_000));
	let id_clone = request_id.clone();

	match web::block(move || rpc.wait_json(&id_clone, rx, timeout)).await {
		Ok(Ok(value)) => HttpResponse::Ok().json(value),
		Ok(Err(err)) => HttpResponse::GatewayTimeout().json(serde_json::json!({
			"ok": false,
			"errorCode": "RAYCAST_AUDIT_TIMEOUT",
			"error": err.to_string(),
		})),
		Err(err) => HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		})),
	}
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AabbOverlapBody {
	#[serde(default)]
	path: Option<String>,
	#[serde(default)]
	mode: Option<String>,
	#[serde(default)]
	min_overlap: Option<f64>,
	#[serde(default)]
	max_pairs: Option<usize>,
	#[serde(default)]
	ignore_names: Option<Vec<String>>,
	#[serde(default = "default_push_mode")]
	exec_mode: String,
	#[serde(default = "default_timeout_ms")]
	timeout_ms: u64,
}

#[post("/aabb-overlap")]
pub async fn studio_aabb_overlap(
	http_request: HttpRequest,
	body: web::Json<AabbOverlapBody>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let core = match router.resolve(&http_request, None, None, None) {
		Ok(core) => core,
		Err(err) => return HttpResponse::NotFound().json(serde_json::json!({ "ok": false, "error": err })),
	};

	let role = match body.exec_mode.as_str() {
		"edit" | "server" | "client" => body.exec_mode.as_str(),
		other => {
			return HttpResponse::BadRequest().json(serde_json::json!({
				"ok": false,
				"errorCode": "INVALID_MODE",
				"error": format!("Invalid mode '{other}'"),
			}));
		}
	};

	if !core.queue().has_client_with_role(role) {
		return HttpResponse::ServiceUnavailable().json(serde_json::json!({
			"ok": false,
			"errorCode": "STUDIO_NOT_CONNECTED",
			"error": format!("No Studio client connected with role '{role}'"),
		}));
	}

	let (request_id, rx) = core.rpc().register();
	if let Err(err) = core.queue().push_to_role(
		AabbOverlapRequest {
			request_id: request_id.clone(),
			path: body.path.clone(),
			mode: body.mode.clone(),
			min_overlap: body.min_overlap,
			max_pairs: body.max_pairs,
			ignore_names: body.ignore_names.clone(),
		},
		role,
	) {
		core.rpc().cancel(&request_id);
		return HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		}));
	}

	let rpc = core.rpc();
	let timeout = Duration::from_millis(body.timeout_ms.clamp(2000, 120_000));
	let id_clone = request_id.clone();

	match web::block(move || rpc.wait_json(&id_clone, rx, timeout)).await {
		Ok(Ok(value)) => HttpResponse::Ok().json(value),
		Ok(Err(err)) => HttpResponse::GatewayTimeout().json(serde_json::json!({
			"ok": false,
			"errorCode": "AABB_OVERLAP_TIMEOUT",
			"error": err.to_string(),
		})),
		Err(err) => HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		})),
	}
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApplyLightingBody {
	#[serde(default)]
	preset: Option<String>,
	#[serde(default)]
	lighting: Option<serde_json::Value>,
	#[serde(default)]
	atmosphere: Option<serde_json::Value>,
	#[serde(default)]
	bloom: Option<serde_json::Value>,
	#[serde(default)]
	sun_rays: Option<serde_json::Value>,
	#[serde(default)]
	color_correction: Option<serde_json::Value>,
	#[serde(default)]
	sky: Option<serde_json::Value>,
	#[serde(default)]
	clear_existing_effects: bool,
	#[serde(default = "default_push_mode")]
	mode: String,
	#[serde(default = "default_timeout_ms")]
	timeout_ms: u64,
}

#[post("/apply-lighting")]
pub async fn studio_apply_lighting(
	http_request: HttpRequest,
	body: web::Json<ApplyLightingBody>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let core = match router.resolve(&http_request, None, None, None) {
		Ok(core) => core,
		Err(err) => return HttpResponse::NotFound().json(serde_json::json!({ "ok": false, "error": err })),
	};

	let role = match body.mode.as_str() {
		"edit" | "server" | "client" => body.mode.as_str(),
		other => {
			return HttpResponse::BadRequest().json(serde_json::json!({
				"ok": false,
				"errorCode": "INVALID_MODE",
				"error": format!("Invalid mode '{other}'"),
			}));
		}
	};

	if !core.queue().has_client_with_role(role) {
		return HttpResponse::ServiceUnavailable().json(serde_json::json!({
			"ok": false,
			"errorCode": "STUDIO_NOT_CONNECTED",
			"error": format!("No Studio client connected with role '{role}'"),
		}));
	}

	let (request_id, rx) = core.rpc().register();
	if let Err(err) = core.queue().push_to_role(
		ApplyLightingRequest {
			request_id: request_id.clone(),
			preset: body.preset.clone(),
			lighting: body.lighting.clone(),
			atmosphere: body.atmosphere.clone(),
			bloom: body.bloom.clone(),
			sun_rays: body.sun_rays.clone(),
			color_correction: body.color_correction.clone(),
			sky: body.sky.clone(),
			clear_existing_effects: body.clear_existing_effects,
		},
		role,
	) {
		core.rpc().cancel(&request_id);
		return HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		}));
	}

	let rpc = core.rpc();
	let timeout = Duration::from_millis(body.timeout_ms.clamp(2000, 60_000));
	let id_clone = request_id.clone();

	match web::block(move || rpc.wait_json(&id_clone, rx, timeout)).await {
		Ok(Ok(value)) => HttpResponse::Ok().json(value),
		Ok(Err(err)) => HttpResponse::GatewayTimeout().json(serde_json::json!({
			"ok": false,
			"errorCode": "APPLY_LIGHTING_TIMEOUT",
			"error": err.to_string(),
		})),
		Err(err) => HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		})),
	}
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TerrainSplineBody {
	#[serde(default)]
	points: Vec<serde_json::Value>,
	#[serde(default)]
	width: Option<f64>,
	#[serde(default)]
	depth: Option<f64>,
	#[serde(default)]
	bank_width: Option<f64>,
	#[serde(default)]
	bank_material: Option<String>,
	#[serde(default)]
	bed_material: Option<String>,
	#[serde(default)]
	material: Option<String>,
	#[serde(default)]
	border_material: Option<String>,
	#[serde(default)]
	border_width: Option<f64>,
	#[serde(default)]
	water_surface_offset: Option<f64>,
	#[serde(default)]
	water_color: Option<serde_json::Value>,
	#[serde(default)]
	water_transparency: Option<f64>,
	#[serde(default)]
	water_wave_size: Option<f64>,
	#[serde(default)]
	water_wave_speed: Option<f64>,
	#[serde(default)]
	water_reflectance: Option<f64>,
	#[serde(default)]
	snap_to_terrain: Option<bool>,
	#[serde(default)]
	flatten: Option<bool>,
	#[serde(default)]
	clear_above: Option<f64>,
	#[serde(default = "default_push_mode")]
	mode: String,
	#[serde(default = "default_timeout_ms")]
	timeout_ms: u64,
}

async fn handle_terrain_spline(
	kind: &str,
	http_request: HttpRequest,
	body: web::Json<TerrainSplineBody>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	if body.points.len() < 2 {
		return HttpResponse::BadRequest().json(serde_json::json!({
			"ok": false,
			"errorCode": "INVALID_POINTS",
			"error": format!("terrain-{kind} requires at least 2 points in 'points'"),
		}));
	}

	let core = match router.resolve(&http_request, None, None, None) {
		Ok(core) => core,
		Err(err) => return HttpResponse::NotFound().json(serde_json::json!({ "ok": false, "error": err })),
	};

	let role = match body.mode.as_str() {
		"edit" | "server" | "client" => body.mode.as_str(),
		other => {
			return HttpResponse::BadRequest().json(serde_json::json!({
				"ok": false,
				"errorCode": "INVALID_MODE",
				"error": format!("Invalid mode '{other}'"),
			}));
		}
	};

	if !core.queue().has_client_with_role(role) {
		return HttpResponse::ServiceUnavailable().json(serde_json::json!({
			"ok": false,
			"errorCode": "STUDIO_NOT_CONNECTED",
			"error": format!("No Studio client connected with role '{role}'"),
		}));
	}

	let (request_id, rx) = core.rpc().register();
	if let Err(err) = core.queue().push_to_role(
		TerrainSplineRequest {
			request_id: request_id.clone(),
			kind: kind.to_owned(),
			points: body.points.clone(),
			width: body.width,
			depth: body.depth,
			bank_width: body.bank_width,
			bank_material: body.bank_material.clone(),
			bed_material: body.bed_material.clone(),
			material: body.material.clone(),
			border_material: body.border_material.clone(),
			border_width: body.border_width,
			water_surface_offset: body.water_surface_offset,
			water_color: body.water_color.clone(),
			water_transparency: body.water_transparency,
			water_wave_size: body.water_wave_size,
			water_wave_speed: body.water_wave_speed,
			water_reflectance: body.water_reflectance,
			snap_to_terrain: body.snap_to_terrain,
			flatten: body.flatten,
			clear_above: body.clear_above,
		},
		role,
	) {
		core.rpc().cancel(&request_id);
		return HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		}));
	}

	let rpc = core.rpc();
	let timeout = Duration::from_millis(body.timeout_ms.clamp(2000, 300_000));
	let id_clone = request_id.clone();

	match web::block(move || rpc.wait_json(&id_clone, rx, timeout)).await {
		Ok(Ok(value)) => HttpResponse::Ok().json(value),
		Ok(Err(err)) => HttpResponse::GatewayTimeout().json(serde_json::json!({
			"ok": false,
			"errorCode": if kind == "river" { "TERRAIN_RIVER_TIMEOUT" } else { "TERRAIN_PATH_TIMEOUT" },
			"error": err.to_string(),
		})),
		Err(err) => HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": err.to_string(),
		})),
	}
}

#[post("/terrain-river")]
pub async fn studio_terrain_river(
	http_request: HttpRequest,
	body: web::Json<TerrainSplineBody>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	handle_terrain_spline("river", http_request, body, router, auth).await
}

#[post("/terrain-path")]
pub async fn studio_terrain_path(
	http_request: HttpRequest,
	body: web::Json<TerrainSplineBody>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	handle_terrain_spline("path", http_request, body, router, auth).await
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;

	#[test]
	fn filters_assistant_command_and_stale_recent_errors() {
		let entries = vec![
			json!({ "ts": 1000, "msg": "Script 'AssistantCommand', Line 3: attempt to index nil", "stack": "Script 'AssistantCommand'" }),
			json!({ "ts": 900, "msg": "Old game error before push", "stack": "ServerScriptService.Combat:12" }),
			json!({ "ts": 1005, "msg": "Fresh game error after push", "stack": "ServerScriptService.Combat:45" }),
		];
		let filtered = filter_push_recent_errors(entries, Some(998));
		assert_eq!(filtered.len(), 1);
		assert_eq!(filtered[0]["msg"], "Fresh game error after push");
	}
}
