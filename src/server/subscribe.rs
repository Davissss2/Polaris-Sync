use actix_msgpack::MsgPack;
use actix_web::{post, web::Data, HttpRequest, HttpResponse};
use log::trace;
use serde::Deserialize;
use std::sync::Arc;

use crate::server::{self, Auth, Router};

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct Request {
	client_id: u32,
	name: String,
	/// Editors that predate the place check do not send these, and are let
	/// through: refusing them would break every plugin in the wild
	#[serde(default)]
	place_id: Option<u64>,
	#[serde(default)]
	game_id: Option<u64>,
	/// Client role: "edit" (default), "server", or "client" (Playtest bridges)
	#[serde(default = "default_role")]
	role: String,
	#[serde(default)]
	team_create: Option<bool>,
}

fn default_role() -> String {
	String::from("edit")
}

#[post("/subscribe")]
async fn main(
	http_request: HttpRequest,
	request: MsgPack<Request>,
	router: Data<Arc<Router>>,
	auth: Data<Auth>,
) -> HttpResponse {
	trace!("Received request: subscribe");

	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let core = match router.resolve(&http_request, None, request.place_id, request.game_id) {
		Ok(core) => core,
		Err(reason) => return HttpResponse::Conflict().body(reason),
	};

	// The plugin chooses what to apply, but a project that is bound to another
	// place must never be served to this editor, not even by mistake
	{
		let project = core.project();

		if let Err(reason) = project.accepts_place(request.place_id, request.game_id) {
			trace!("Rejected subscription from {}: {reason}", request.name);

			return HttpResponse::Conflict().body(reason);
		}
	}

	// Prevent two different Roblox Studio windows from editing the same project
	// simultaneously (which would corrupt disk/Studio via competing syncback).
	// Playtest server/client bridges are always allowed alongside the Edit client.
	if request.role == "edit" {
		if let Some((other_id, other_name)) = core.queue().has_other_edit_client(request.client_id) {
			trace!(
				"Rejected duplicate edit subscription from {} (client {}); already attached: {} (client {})",
				request.name,
				request.client_id,
				other_name,
				other_id
			);
			return HttpResponse::Conflict().body(format!(
				"Another Roblox Studio instance ('{other_name}') is already connected to this project. Disconnect it first or serve on a separate project/port."
			));
		}
	}

	let mode = if request.role == "edit" { "edit" } else { "play" };
	core.note_studio_info(request.place_id, request.game_id, Some(mode), request.team_create);

	let subscribed = core
		.queue()
		.subscribe_with_role(request.client_id, &request.name, &request.role);

	if subscribed.is_ok() {
		router.register_client(request.client_id, &core);
		HttpResponse::Ok().body("Subscribed successfully")
	} else {
		HttpResponse::BadRequest().body("Already subscribed")
	}
}
