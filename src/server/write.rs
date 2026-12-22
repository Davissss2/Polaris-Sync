use actix_msgpack::MsgPack;
use actix_web::{post, web::Data, HttpRequest, HttpResponse};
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
	let core = match router.resolve(&http_request, Some(request.client_id), None, None) {
		Ok(core) => core,
		Err(err) => return HttpResponse::NotFound().body(err),
	};

	if !core.queue().is_subscribed(request.client_id) {
		return HttpResponse::Unauthorized().body("Not subscribed");
	}

	core.processor().write(request);

	HttpResponse::Ok().body("Written changes successfully")
}
