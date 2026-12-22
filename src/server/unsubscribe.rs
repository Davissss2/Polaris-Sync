use actix_msgpack::MsgPack;
use actix_web::{post, web::Data, HttpRequest, HttpResponse};
use log::trace;
use std::sync::Arc;

use crate::server::{self, Auth, AuthRequest, Router};

#[post("/unsubscribe")]
pub async fn main(
	http_request: HttpRequest,
	request: MsgPack<AuthRequest>,
	router: Data<Arc<Router>>,
	auth: Data<Auth>,
) -> HttpResponse {
	trace!("Received request: unsubscribe");

	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let core = match router.resolve(&http_request, Some(request.client_id), None, None) {
		Ok(core) => core,
		Err(err) => return HttpResponse::NotFound().body(err),
	};

	let unsubscribed = core.queue().unsubscribe(request.client_id);
	router.unregister_client(request.client_id);

	if !core.queue().is_in_playtest() {
		core.set_client_relay_ready(false);
		core.note_studio_info(None, None, Some("edit"), None);
	}

	if unsubscribed.is_ok() {
		HttpResponse::Ok().body("Unsubscribed successfully")
	} else {
		HttpResponse::BadRequest().body("Not subscribed")
	}
}
