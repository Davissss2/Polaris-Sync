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
use rbx_dom_weak::{types::Variant, ustr, InstanceBuilder, WeakDom};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
	fs::{self, File},
	io::BufWriter,
	path::PathBuf,
	sync::Arc,
	time::Duration,
};

use crate::{
	core::{
		changes::Changes,
		hash,
		processor::read,
		rpc::InspectFileResult,
		snapshot::{AddedSnapshot, Snapshot, UpdatedSnapshot},
	},
	luau_check::{self, SyntaxIssue},
	server::{
		self, Auth, CompileCheckRequest, DiffRequest, InspectFileRequest, PullInstanceRequest, PullRequest, Router,
		SavePlaceRequest, SyncAckRequest, SyncChanges, VerifySyncRequest,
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
	#[serde(default = "default_push_mode")]
	mode: String,
	#[serde(default = "default_timeout_ms")]
	timeout_ms: u64,
}

fn default_push_mode() -> String {
	String::from("edit")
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
	mismatched: Vec<MismatchedScript>,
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
				place_id: None,
				universe_id: None,
				project_name: None,
				scripts_only: body.scripts_only.unwrap_or(false),
				additions: 0,
				updates: 0,
				removals: 0,
				validation_errors: Vec::new(),
				compile_errors: Vec::new(),
				error: Some(format!(
					"Invalid push mode '{other}'. Expected one of: edit, server, client"
				)),
			});
		}
	};

	let core = match router.resolve(&http_request, None, None, None) {
		Ok(core) => core,
		Err(err) => {
			return HttpResponse::NotFound().json(PushResponse {
				ok: false,
				error_code: Some(String::from("PROJECT_NOT_FOUND")),
				mode,
				dry_run: body.dry_run,
				studio_connected: false,
				acknowledged: false,
				in_sync: false,
				checked_scripts: 0,
				mismatched: Vec::new(),
				place_id: None,
				universe_id: None,
				project_name: None,
				scripts_only: body.scripts_only.unwrap_or(false),
				additions: 0,
				updates: 0,
				removals: 0,
				validation_errors: Vec::new(),
				compile_errors: Vec::new(),
				error: Some(err),
			});
		}
	};

	let studio_connected = core.queue().has_client_with_role("edit");
	let place_id = core.place();
	let universe_id = core.game_id();
	let project_name = Some(core.name());
	let effective_scripts_only = body.scripts_only.unwrap_or_else(|| core.scripts_only());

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
			place_id,
			universe_id,
			project_name,
			scripts_only: effective_scripts_only,
			additions: 0,
			updates: 0,
			removals: 0,
			validation_errors: Vec::new(),
			compile_errors: Vec::new(),
			error: Some(msg),
		});
	}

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
				place_id,
				universe_id,
				project_name,
				scripts_only: effective_scripts_only,
				additions: 0,
				updates: 0,
				removals: 0,
				validation_errors: Vec::new(),
				compile_errors: Vec::new(),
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
			place_id,
			universe_id,
			project_name,
			scripts_only: effective_scripts_only,
			additions: changes.additions.len(),
			updates: changes.updates.len(),
			removals: changes.removals.len(),
			validation_errors: issues,
			compile_errors,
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
				place_id,
				universe_id,
				project_name,
				scripts_only: effective_scripts_only,
				additions,
				updates,
				removals,
				validation_errors: Vec::new(),
				compile_errors: Vec::new(),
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
			place_id,
			universe_id,
			project_name,
			scripts_only: effective_scripts_only,
			additions,
			updates,
			removals,
			validation_errors: Vec::new(),
			compile_errors: Vec::new(),
			error: Some(String::from(
				"No Studio editor connected. Open Studio and connect Polaris (or enable AutoConnect).",
			)),
		});
	}

	// Pre-push real Studio `loadstring` compile check on incoming changes before touching DataModel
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
						place_id,
						universe_id,
						project_name,
						scripts_only: effective_scripts_only,
						additions,
						updates,
						removals,
						validation_errors: Vec::new(),
						compile_errors,
						error: Some(String::from(
							"Luau compilation failed in Studio (loadstring); push aborted",
						)),
					});
				}
			}
		}
	}

	if !body.dry_run && !changes.is_empty() {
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
				place_id,
				universe_id,
				project_name,
				scripts_only: effective_scripts_only,
				additions,
				updates,
				removals,
				validation_errors: Vec::new(),
				compile_errors: Vec::new(),
				error: Some(err.to_string()),
			});
		}
	}

	// Verify real SHA-256 of every synced script against Studio's live `script.Source`
	// (and compile with Studio's real `loadstring` when validate=true) so `updates: 0`
	// from the file-watcher is never blind.
	let script_entries = core.collect_script_hashes();
	let expected_checked = script_entries.len();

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

	let verify_reply = run_verify(script_entries.clone(), body.validate).await;

	let (mut acked, mut in_sync, mut checked_scripts, mut mismatched, mut compile_errors) =
		if let Some(ref val) = verify_reply {
			let mismatched = parse_mismatched(val);
			let compile_errors = parse_compile_errors(val);
			let checked = val
				.get("checkedScripts")
				.and_then(Value::as_u64)
				.map(|n| n as usize)
				.unwrap_or(expected_checked);
			let synced = val.get("inSync").and_then(Value::as_bool).unwrap_or(mismatched.is_empty());
			(true, synced, checked, mismatched, compile_errors)
		} else {
			// Fallback to simple SyncAckRequest for older plugins that don't handle VerifySyncRequest yet
			let (request_id, rx) = core.rpc().register();
			let _ = core.queue().push_to_role(
				SyncAckRequest {
					request_id: request_id.clone(),
				},
				"edit",
			);
			let rpc = core.rpc();
			let id_clone = request_id.clone();
			let fallback_ack = web::block(move || rpc.wait_json(&id_clone, rx, timeout))
				.await
				.ok()
				.and_then(Result::ok)
				.is_some();
			(fallback_ack, fallback_ack, 0, Vec::new(), Vec::new())
		};

	// Auto-reconcile any SHA-256 drifted scripts in Studio when not dry-run.
	// When `force_full` is set and the connected plugin is older (no VerifySyncRequest reply),
	// push all tracked scripts unconditionally.
	let force_push_all = body.force_full && verify_reply.is_none();
	if !body.dry_run && ((!mismatched.is_empty() && compile_errors.is_empty()) || force_push_all) {
		let drifted_refs: Vec<rbx_dom_weak::types::Ref> = if force_push_all {
			script_entries.iter().map(|entry| entry.id).collect()
		} else {
			script_entries
				.iter()
				.filter(|entry| {
					mismatched
						.iter()
						.any(|m| m.path == entry.path || m.file == entry.file)
				})
				.map(|entry| entry.id)
				.collect()
		};

		let reconcile = core.build_script_reconcile_changes(&drifted_refs);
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
				let reconciled_count = reconcile.updates.len();
				if core.queue().push_to_role(SyncChanges(reconcile), "edit").is_ok() {
					updates += reconciled_count;
					if let Some(ref val) = run_verify(script_entries, body.validate).await {
						mismatched = parse_mismatched(val);
						compile_errors = parse_compile_errors(val);
						checked_scripts = val
							.get("checkedScripts")
							.and_then(Value::as_u64)
							.map(|n| n as usize)
							.unwrap_or(expected_checked);
						in_sync = val.get("inSync").and_then(Value::as_bool).unwrap_or(mismatched.is_empty());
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
			place_id,
			universe_id,
			project_name,
			scripts_only: effective_scripts_only,
			additions,
			updates,
			removals,
			validation_errors: Vec::new(),
			compile_errors,
			error: Some(String::from("Luau compilation failed in Studio (loadstring)")),
		});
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
		place_id,
		universe_id,
		project_name,
		scripts_only: effective_scripts_only,
		additions,
		updates,
		removals,
		validation_errors: Vec::new(),
		compile_errors: Vec::new(),
		error: None,
	})
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DiffBody {
	#[serde(default)]
	scripts_only: Option<bool>,
	#[serde(default = "default_timeout_ms")]
	timeout_ms: u64,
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
			"error": "No Studio editor connected to compute live diff",
		}));
	}

	let scripts_only = body.scripts_only.unwrap_or_else(|| core.scripts_only());
	let (request_id, rx) = core.rpc().register();

	if let Err(err) = core.queue().push_to_role(
		DiffRequest {
			request_id: request_id.clone(),
			scripts_only,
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
			"error": "No Studio editor connected to pull from",
		}));
	}

	let scripts_only = body.scripts_only.unwrap_or_else(|| core.scripts_only());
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
struct SyncFileBody {
	path: PathBuf,
	#[serde(default = "default_direction")]
	direction: String,
	#[serde(default)]
	expected_hash: Option<String>,
	#[serde(default)]
	force: bool,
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

	let core = match router.resolve(&http_request, None, None, None) {
		Ok(core) => core,
		Err(err) => {
			return HttpResponse::NotFound().json(SyncFileResponse {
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

	let Some(instance_id) = core.find_ref_for_path(&full_path) else {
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

	let disk_changed = disk_hash != tree_hash;
	let studio_changed = studio_hash.is_some() && studio_hash != tree_hash;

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
			if studio_changed && !body.force {
				return HttpResponse::Conflict().json(SyncFileResponse {
					ok: false,
					path: path_str,
					direction: String::from("push"),
					changed: false,
					drift: true,
					disk_hash,
					studio_hash,
					expected_hash: body.expected_hash.clone(),
					validation_errors: Vec::new(),
					error: Some(String::from(
						"Studio copy drifted from last synced version; pull first or pass --force",
					)),
				});
			}
			"push"
		}
		"pull" => {
			if disk_changed && !body.force {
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
			if disk_changed && studio_changed && !body.force {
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

	let core = match router.resolve(&http_request, Some(body.client_id), body.place_id, body.game_id) {
		Ok(core) => core,
		Err(err) => return HttpResponse::NotFound().body(err),
	};

	core.queue().touch(body.client_id);
	if let Some(in_playtest) = body.in_playtest {
		core.queue().set_playtest(body.client_id, in_playtest);
		if !in_playtest {
			core.queue().set_all_edit_playtest(false);
		}
	} else if body.mode.as_deref() == Some("edit") {
		core.queue().set_all_edit_playtest(false);
	}
	core.note_studio_info(body.place_id, body.game_id, body.mode.as_deref(), body.team_create);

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
