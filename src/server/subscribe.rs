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
pub async fn main(
	http_request: HttpRequest,
	request: MsgPack<Request>,
	router: Data<Arc<Router>>,
	auth: Data<Auth>,
) -> HttpResponse {
	trace!("Received request: subscribe");

	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	let place_id = request.place_id.filter(|&id| id != 0);
	let game_id = request.game_id.filter(|&id| id != 0);

	let is_play_bridge = request.role == "server" || request.role == "client";
	let core = if is_play_bridge {
		match router.resolve_playtest_bridge(&http_request, place_id, game_id, Some(&request.name)) {
			Ok(core) => core,
			Err(reason) => return HttpResponse::Conflict().body(reason),
		}
	} else {
		match router.resolve_with_name(&http_request, None, place_id, game_id, Some(&request.name)) {
			Ok(core) => core,
			Err(reason) => return HttpResponse::Conflict().body(reason),
		}
	};

	// The plugin chooses what to apply, but a project that is bound to another
	// place must never be served to this editor, not even by mistake.
	// Playtest bridges already belong to the open Studio place and may report
	// transient placeId=0 on Team Create Client startup, so only enforce on edit.
	if !is_play_bridge && !core.live_only() {
		let project = core.project();

		if let Err(reason) = project.accepts_place(place_id, game_id) {
			trace!("Rejected subscription from {}: {reason}", request.name);

			return HttpResponse::Conflict().body(reason);
		}

		// In multi-project/workspace mode, also refuse attaching an unbound published place
		if router.is_multi() {
			if let Err((code, reason)) = project.check_strict_place_binding(place_id, game_id) {
				trace!(
					"Rejected unbound workspace subscription from {}: {reason}",
					request.name
				);
				return HttpResponse::Conflict().body(format!("{code}: {reason}"));
			}
		}
	}

	// Prevent two different Roblox Studio windows from editing the same project
	// simultaneously (which would corrupt disk/Studio via competing syncback).
	// Evict stale listeners from the same place (e.g. Studio crash or Edit<->Play reload).
	// Playtest server/client bridges are always allowed alongside the Edit client.
	if request.role == "edit" {
		core.queue()
			.evict_stale_same_name_edit(request.client_id, &request.name, 3_000);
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
	core.note_studio_info(place_id, game_id, Some(mode), request.team_create);
	if request.role == "server" {
		core.set_client_relay_ready(false);
	}

	let subscribed = core
		.queue()
		.subscribe_with_role(request.client_id, &request.name, &request.role);

	if subscribed.is_ok() {
		router.register_client(request.client_id, &core);
		if request.role == "server" {
			router.clear_expected_playtest_if_matches(&core);
		}
		HttpResponse::Ok().body("Subscribed successfully")
	} else {
		HttpResponse::BadRequest().body("Already subscribed")
	}
}
