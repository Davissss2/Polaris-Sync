use actix_msgpack::MsgPack;
use actix_web::{post, web, HttpRequest, HttpResponse};
use log::{error, trace};
use serde::Deserialize;
use std::{sync::Arc, time::Duration};

use crate::{
	core::rpc::ExecResult,
	luau_check,
	server::{self, Auth, Router},
	studio,
};

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct Request {
	code: String,
	#[serde(default)]
	focus: bool,
	#[serde(default = "default_mode")]
	mode: String,
	#[serde(default = "default_timeout_ms")]
	timeout_ms: u64,
	#[serde(default)]
	wait: Option<bool>,
	#[serde(default = "default_validate")]
	validate: bool,
	#[serde(default)]
	rollback: bool,
}

fn default_mode() -> String {
	String::from("edit")
}

fn default_timeout_ms() -> u64 {
	15_000
}

fn default_validate() -> bool {
	true
}

struct ActiveExecGuard {
	core: Arc<crate::core::Core>,
	mode: String,
	request_id: String,
}

impl Drop for ActiveExecGuard {
	fn drop(&mut self) {
		self.core.end_exec(&self.mode, &self.request_id);
	}
}

fn detect_heavy_sync_hint(code: &str) -> Option<&'static str> {
	if code.contains("ReadVoxels")
		|| code.contains("WriteVoxels")
		|| code.contains("FillBlock")
		|| code.contains("FillBall")
	{
		return Some(
			"Code calls Terrain voxel APIs (ReadVoxels/WriteVoxels/Fill*) which run synchronously on Studio's main thread and block the coroutine watchdog; prefer Terrain:ReplaceMaterial where possible, chunk regions with task.wait(), or increase timeout (--timeout <sec> / timeout=<sec> up to 300s).",
		);
	}
	if code.contains("CreateMeshPartAsync") || code.contains("LoadAsset") || code.contains("InsertService") {
		return Some(
			"Code performs bulk asset/mesh network loads; pass `--timeout 90` (CLI) or `timeout=90` (MCP, up to 300s) or split into smaller batches.",
		);
	}
	if code.contains("GetDescendants") {
		return Some(
			"Code traverses GetDescendants(); if iterating over a large place without yielding, yield periodically with task.wait() or increase timeout up to 300s.",
		);
	}
	None
}

#[post("/exec")]
pub async fn main(
	http_request: HttpRequest,
	request: MsgPack<Request>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	trace!("Received request: exec");

	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let core = match router.resolve(&http_request, None, None, None) {
		Ok(core) => core,
		Err(err) => {
			return HttpResponse::NotFound().json(ExecResult {
				request_id: String::new(),
				ok: false,
				error_code: Some(String::from("PROJECT_NOT_FOUND")),
				result: serde_json::Value::Null,
				logs: Vec::new(),
				error: Some(err),
				traceback: None,
				mapped_stack: Vec::new(),
				mode: request.mode.clone(),
				duration_ms: 0,
			});
		}
	};

	let mode = match request.mode.as_str() {
		"edit" | "server" | "client" => request.mode.clone(),
		other => {
			return HttpResponse::BadRequest().json(ExecResult {
				request_id: String::new(),
				ok: false,
				error_code: Some(String::from("INVALID_MODE")),
				result: serde_json::Value::Null,
				logs: Vec::new(),
				error: Some(format!(
					"Invalid execution mode '{other}'. Expected one of: edit, server, client"
				)),
				traceback: None,
				mapped_stack: Vec::new(),
				mode: other.to_owned(),
				duration_ms: 0,
			});
		}
	};

	if request.validate {
		let issues = luau_check::validate_luau(&request.code, Some("<exec>"));
		if !issues.is_empty() {
			let msg = issues
				.iter()
				.map(|i| format!("line {}:{}: {}", i.line, i.column, i.message))
				.collect::<Vec<_>>()
				.join("; ");
			return HttpResponse::BadRequest().json(ExecResult {
				request_id: String::new(),
				ok: false,
				error_code: Some(String::from("LUAU_SYNTAX_ERROR")),
				result: serde_json::Value::Null,
				logs: Vec::new(),
				error: Some(format!("Luau syntax error before execution: {msg}")),
				traceback: None,
				mapped_stack: Vec::new(),
				mode,
				duration_ms: 0,
			});
		}
	}

	let queue = core.queue();

	// Explicit Edit vs Play guard: refuse mutating/running `edit` code during Playtest
	if mode == "edit" && core.is_in_play_mode() {
		return HttpResponse::Conflict().json(ExecResult {
			request_id: String::new(),
			ok: false,
			error_code: Some(String::from("IN_PLAY_MODE")),
			result: serde_json::Value::Null,
			logs: Vec::new(),
			error: Some(String::from(
				"Studio is currently in Playtest mode. Refusing to execute 'edit' mode code during Playtest; pass mode='server' or mode='client', or stop Playtest first.",
			)),
			traceback: None,
				mapped_stack: Vec::new(),
			mode,
			duration_ms: 0,
		});
	}

	if !queue.has_client_with_role(&mode) {
		if (mode == "server" || mode == "client") && queue.has_client_with_role("edit") && !core.is_in_play_mode() {
			return HttpResponse::Conflict().json(ExecResult {
				request_id: String::new(),
				ok: false,
				error_code: Some(String::from("NOT_IN_PLAY_MODE")),
				result: serde_json::Value::Null,
				logs: Vec::new(),
				error: Some(format!(
					"Studio is in Edit mode, not Playtest. Start Playtest before running mode='{mode}', or use mode='edit'."
				)),
				traceback: None,
				mapped_stack: Vec::new(),
				mode,
				duration_ms: 0,
			});
		}

		let hint = if mode == "edit" {
			"No Studio editor connected to this session. Connect the Polaris plugin in Studio first."
		} else {
			"No Playtest bridge connected for this mode. Start Playtest in Studio first."
		};
		return HttpResponse::ServiceUnavailable().json(ExecResult {
			request_id: String::new(),
			ok: false,
			error_code: Some(String::from("STUDIO_NOT_CONNECTED")),
			result: serde_json::Value::Null,
			logs: Vec::new(),
			error: Some(hint.to_owned()),
			traceback: None,
			mapped_stack: Vec::new(),
			mode,
			duration_ms: 0,
		});
	}

	let wait_for_result = request.wait.unwrap_or(true);
	let (request_id, rx) = if wait_for_result {
		let (id, rx) = core.rpc().register();
		(Some(id), Some(rx))
	} else {
		(None, None)
	};

	let _exec_guard = if let Some(ref req_id) = request_id {
		if let Err(elapsed) = core.try_begin_exec(&mode, req_id) {
			core.rpc().cancel(req_id);
			return HttpResponse::Conflict().json(ExecResult {
				request_id: String::new(),
				ok: false,
				error_code: Some(String::from("EXEC_BUSY")),
				result: serde_json::Value::Null,
				logs: Vec::new(),
				error: Some(format!(
					"Studio is already executing a previous '{mode}' script ({:.1}s elapsed). Wait for the active batch to finish before sending another exec.",
					elapsed.as_secs_f64()
				)),
				traceback: None,
				mapped_stack: Vec::new(),
				mode,
				duration_ms: 0,
			});
		}
		Some(ActiveExecGuard {
			core: core.clone(),
			mode: mode.clone(),
			request_id: req_id.clone(),
		})
	} else {
		None
	};

	let exec_timeout_ms = request.timeout_ms.clamp(1000, crate::constants::MAX_EXEC_TIMEOUT_MS);
	let pushed = queue.push_to_role(
		server::ExecuteCode {
			code: request.code.clone(),
			request_id: request_id.clone(),
			mode: Some(mode.clone()),
			rollback: request.rollback,
			timeout_ms: Some(exec_timeout_ms),
		},
		&mode,
	);

	if request.focus {
		if let Some(name) = queue.get_first_non_internal_listener_name() {
			match studio::focus(Some(name)) {
				Ok(()) => (),
				Err(err) => error!("Failed to focus Roblox Studio: {err}"),
			}
		}
	}

	match pushed {
		Ok(true) => {}
		Ok(false) => {
			if let Some(id) = request_id {
				core.rpc().cancel(&id);
			}
			return HttpResponse::ServiceUnavailable().json(ExecResult {
				request_id: String::new(),
				ok: false,
				error_code: Some(String::from("STUDIO_NOT_CONNECTED")),
				result: serde_json::Value::Null,
				logs: Vec::new(),
				error: Some(format!("No Studio client available in '{mode}' mode")),
				traceback: None,
				mapped_stack: Vec::new(),
				mode,
				duration_ms: 0,
			});
		}
		Err(err) => {
			if let Some(id) = request_id {
				core.rpc().cancel(&id);
			}
			return HttpResponse::InternalServerError().json(ExecResult {
				request_id: String::new(),
				ok: false,
				error_code: None,
				result: serde_json::Value::Null,
				logs: Vec::new(),
				error: Some(err.to_string()),
				traceback: None,
				mapped_stack: Vec::new(),
				mode,
				duration_ms: 0,
			});
		}
	}

	if let (Some(req_id), Some(rx)) = (request_id, rx) {
		// Give Studio's in-process watchdog a short grace buffer to cancel the coroutine
		// and POST partial logs back before the server falls back to its own timeout.
		let server_wait = Duration::from_millis(exec_timeout_ms.saturating_add(2_500));
		let rpc = core.rpc();
		let id_clone = req_id.clone();

		let waited = web::block(move || rpc.wait_json(&id_clone, rx, server_wait)).await;

		match waited {
			Ok(Ok(value)) => match serde_json::from_value::<ExecResult>(value.clone()) {
				Ok(mut exec_res) => {
					core.clear_exec_timeout(&mode);
					core.enrich_exec_result(&mut exec_res);
					HttpResponse::Ok().json(exec_res)
				}
				Err(_) => HttpResponse::Ok().json(value),
			},
			Ok(Err(err)) => {
				let prev_timeout_age = core.recent_exec_timeout_age(&mode);
				core.note_exec_timeout(&mode);
				let mut notes: Vec<String> = Vec::new();
				if mode == "edit" && core.is_in_play_mode() {
					notes.push(String::from(
						"Studio is currently in Playtest mode (Edit DataModel is paused); stop Playtest or use mode='server'.",
					));
				} else if !queue.has_client_with_role(&mode) {
					notes.push(format!("Studio '{mode}' client disconnected while executing."));
				} else if let Some(age) = prev_timeout_age {
					notes.push(format!(
						"Studio may still be busy processing a previous timed-out batch ({:.1}s ago) that blocked the main thread.",
						age.as_secs_f64()
					));
				}
				if let Some(heavy_hint) = detect_heavy_sync_hint(&request.code) {
					notes.push(heavy_hint.to_owned());
				} else {
					notes.push(String::from(
						"Studio may be busy with a heavy batch or sync; pass `--timeout <sec>` (CLI) or `timeout=<sec>` (MCP, up to 300s).",
					));
				}
				let error_code = if mode == "edit" && core.is_in_play_mode() {
					"IN_PLAY_MODE"
				} else {
					"EXEC_TIMEOUT"
				};
				HttpResponse::GatewayTimeout().json(ExecResult {
					request_id: req_id,
					ok: false,
					error_code: Some(String::from(error_code)),
					result: serde_json::Value::Null,
					logs: Vec::new(),
					error: Some(format!("{err} — {}", notes.join(" "))),
					traceback: None,
					mapped_stack: Vec::new(),
					mode,
					duration_ms: exec_timeout_ms,
				})
			}
			Err(err) => HttpResponse::InternalServerError().json(ExecResult {
				request_id: req_id,
				ok: false,
				error_code: None,
				result: serde_json::Value::Null,
				logs: Vec::new(),
				error: Some(err.to_string()),
				traceback: None,
				mapped_stack: Vec::new(),
				mode,
				duration_ms: 0,
			}),
		}
	} else {
		HttpResponse::Ok().json(ExecResult {
			request_id: String::new(),
			ok: true,
			error_code: None,
			result: serde_json::Value::Null,
			logs: Vec::new(),
			error: None,
			traceback: None,
			mapped_stack: Vec::new(),
			mode,
			duration_ms: 0,
		})
	}
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExecResultPost {
	#[serde(default)]
	client_id: Option<u32>,
	#[serde(flatten)]
	result: ExecResult,
}

/// Studio plugin reports structured execution output here (JSON).
#[post("/exec/result")]
pub async fn result_json(
	http_request: HttpRequest,
	body: web::Json<ExecResultPost>,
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

	let payload = match serde_json::to_value(&body.result) {
		Ok(v) => v,
		Err(err) => return HttpResponse::BadRequest().body(err.to_string()),
	};

	core.clear_exec_timeout(&body.result.mode);
	if core.rpc().complete(&body.result.request_id, payload) {
		HttpResponse::Ok().finish()
	} else {
		HttpResponse::NotFound().body("Unknown or expired exec requestId")
	}
}

/// Studio plugin reports structured execution output here (MsgPack).
#[post("/exec/result-mp")]
pub async fn result_msgpack(
	http_request: HttpRequest,
	body: MsgPack<ExecResultPost>,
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

	let payload = match serde_json::to_value(&body.result) {
		Ok(v) => v,
		Err(err) => return HttpResponse::BadRequest().body(err.to_string()),
	};

	core.clear_exec_timeout(&body.result.mode);
	if core.rpc().complete(&body.result.request_id, payload) {
		HttpResponse::Ok().finish()
	} else {
		HttpResponse::NotFound().body("Unknown or expired exec requestId")
	}
}
