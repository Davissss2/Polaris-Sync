use actix_msgpack::{MsgPack, MsgPackResponseBuilder};
use actix_web::{post, web::Data, HttpRequest, HttpResponse};
use log::trace;
use rbx_dom_weak::types::Ref;
use serde::Deserialize;
use std::sync::Arc;

use crate::server::{self, Auth, Router};

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct Request {
	instance: Ref,
	#[serde(default)]
	client_id: Option<u32>,
}

#[post("/snapshot")]
pub async fn main(
	http_request: HttpRequest,
	request: MsgPack<Request>,
	router: Data<Arc<Router>>,
	auth: Data<Auth>,
) -> HttpResponse {
	trace!("Received request: snapshot");

	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let core = match router.resolve_plugin_sync_core(&http_request, request.client_id) {
		Ok(core) => core,
		Err(err) => return HttpResponse::NotFound().body(err),
	};

	if let Err((code, reason)) = core.check_write_place_binding() {
		return HttpResponse::Conflict().body(format!("{code}: {reason}"));
	}

	HttpResponse::Ok().msgpack(core.snapshot(request.instance))
}
