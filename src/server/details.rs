use actix_msgpack::MsgPackResponseBuilder;
use actix_web::{get, web::Data, HttpRequest, HttpResponse, Responder};
use log::trace;
use std::sync::Arc;

use crate::{project::ProjectDetails, server::Router};

#[get("/details")]
async fn main(http_request: HttpRequest, router: Data<Arc<Router>>) -> impl Responder {
	trace!("Received request: details");

	let core = match router.resolve(&http_request, None, None, None) {
		Ok(core) => core,
		Err(err) => return HttpResponse::NotFound().body(err),
	};

	let details = ProjectDetails::from_project(&core.project(), &core.tree()).with_scripts_only(core.scripts_only());
	HttpResponse::Ok().msgpack(details)
}
