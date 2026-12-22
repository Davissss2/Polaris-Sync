use actix_msgpack::{MsgPack, MsgPackResponseBuilder};
use actix_web::{post, web, HttpRequest, HttpResponse};
use log::trace;
use std::sync::Arc;

use crate::server::{self, Auth, AuthRequest, Router};

#[post("/read")]
pub async fn main(
	http_request: HttpRequest,
	request: MsgPack<AuthRequest>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	trace!("Received request: read");

	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let id = request.client_id;
	let core = match router.resolve(&http_request, Some(id), None, None) {
		Ok(core) => core,
		Err(err) => return HttpResponse::NotFound().body(err),
	};

	let queue = core.queue();

	if !queue.is_subscribed(id) {
		return HttpResponse::Unauthorized().body("Not subscribed");
	}

	match web::block(move || queue.get_timeout(id)).await {
		Ok(Ok(message)) => HttpResponse::Ok().msgpack(message),
		Ok(Err(err)) => HttpResponse::InternalServerError().body(err.to_string()),
		Err(err) => HttpResponse::InternalServerError().body(err.to_string()),
	}
}
