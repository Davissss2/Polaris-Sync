use actix_msgpack::MsgPack;
use actix_web::{post, web, web::Data, HttpRequest, HttpResponse};
use log::trace;
use std::sync::Arc;

use crate::{
	core::processor::WriteRequest,
	server::{self, Auth, Router},
};

#[post("/write")]
pub async fn main(
	http_request: HttpRequest,
	request: MsgPack<WriteRequest>,
	router: Data<Arc<Router>>,
	auth: Data<Auth>,
) -> HttpResponse {
	trace!("Received request: write");

	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let request = request.0;
	let core = match router.resolve_plugin_sync_core(&http_request, Some(request.client_id)) {
		Ok(core) => core,
		Err(err) => return HttpResponse::NotFound().body(err),
	};

	if !core.queue().is_subscribed(request.client_id) {
		return HttpResponse::Unauthorized().body("Not subscribed");
	}

	let pull_active = core.is_pull_active();
	let force = request.force || pull_active;
	let processor = core.processor();

	let report = match web::block(move || processor.write_sync(request, force)).await {
		Ok(Ok(report)) => report,
		Ok(Err(err)) => {
			return HttpResponse::InternalServerError().json(serde_json::json!({
				"ok": false,
				"error": err.to_string(),
			}));
		}
		Err(err) => {
			return HttpResponse::InternalServerError().json(serde_json::json!({
				"ok": false,
				"error": err.to_string(),
			}));
		}
	};

	if pull_active {
		core.record_pull_write(report.clone());
	}

	if !report.accepted {
		return HttpResponse::Conflict().json(serde_json::json!({
			"ok": false,
			"error": report.rejected_reason.unwrap_or_else(|| String::from("Write batch rejected")),
			"filesWritten": report.files_written,
			"writtenPaths": report.written_paths,
		}));
	}

	if !report.errors.is_empty() && report.files_written == 0 {
		return HttpResponse::InternalServerError().json(serde_json::json!({
			"ok": false,
			"error": report.errors.join("; "),
			"filesWritten": 0,
			"writtenPaths": [],
			"errors": report.errors,
		}));
	}

	HttpResponse::Ok().json(serde_json::json!({
		"ok": true,
		"filesWritten": report.files_written,
		"writtenPaths": report.written_paths,
		"errors": report.errors,
	}))
}
