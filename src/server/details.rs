use actix_msgpack::MsgPackResponseBuilder;
use actix_web::{get, web::Data, HttpRequest, HttpResponse, Responder};
use log::trace;
use std::sync::Arc;

use crate::{plugin_target, project::ProjectDetails, server::Router};

fn query_param(query: &str, key: &str) -> Option<String> {
	for pair in query.split('&') {
		if let Some((k, v)) = pair.split_once('=') {
			if k == key && !v.is_empty() {
				return Some(url_decode(v));
			}
		}
	}
	None
}

fn url_decode(input: &str) -> String {
	let bytes = input.as_bytes();
	let mut out = Vec::with_capacity(bytes.len());
	let mut i = 0;
	while i < bytes.len() {
		if bytes[i] == b'%' && i + 2 < bytes.len() {
			if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
				if let Ok(val) = u8::from_str_radix(hex, 16) {
					out.push(val);
					i += 3;
					continue;
				}
			}
		} else if bytes[i] == b'+' {
			out.push(b' ');
			i += 1;
			continue;
		}
		out.push(bytes[i]);
		i += 1;
	}
	String::from_utf8_lossy(&out).into_owned()
}

#[get("/details")]
pub async fn main(http_request: HttpRequest, router: Data<Arc<Router>>) -> impl Responder {
	trace!("Received request: details");

	let query = http_request.query_string();
	let req_place_id = query_param(query, "placeId")
		.and_then(|v| v.parse::<u64>().ok())
		.filter(|&id| id != 0);
	let req_game_id = query_param(query, "gameId")
		.and_then(|v| v.parse::<u64>().ok())
		.filter(|&id| id != 0);
	let req_place_name = query_param(query, "placeName");

	let core = match router.resolve_with_name(
		&http_request,
		None,
		req_place_id,
		req_game_id,
		req_place_name.as_deref(),
	) {
		Ok(core) => core,
		Err(err) => return HttpResponse::NotFound().body(err),
	};

	let active_editors = core.queue().active_edit_clients();
	let occupied = !active_editors.is_empty();
	let connected_client = active_editors.first().map(|(_, name)| name.clone());

	let has_baseline = core.has_baseline();
	let initial_sync_mode = core.initial_sync_mode();
	let details = ProjectDetails::from_project(&core.project(), &core.tree())
		.with_scripts_only(core.scripts_only())
		.with_initial_sync(initial_sync_mode, has_baseline)
		.with_live_only(core.live_only())
		.with_occupancy(occupied, connected_client)
		.with_plugin_target(plugin_target::read_active_for(
			req_place_id,
			req_game_id,
			req_place_name.as_deref(),
		));
	HttpResponse::Ok().msgpack(details)
}
