use actix_web::{post, web, HttpRequest, HttpResponse};
use log::trace;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use crate::{
	plugin_target,
	server::{self, Auth, Router, SwitchServer},
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SwitchServerBody {
	#[serde(default = "default_host")]
	host: String,
	port: u16,
	#[serde(default)]
	nonce: Option<u64>,
	#[serde(default)]
	place_ids: Vec<u64>,
	#[serde(default)]
	game_id: Option<u64>,
	#[serde(default)]
	place_name: Option<String>,
	#[serde(default)]
	from_port: Option<u16>,
	#[serde(default)]
	force: bool,
	#[serde(default = "default_true")]
	write_directive: bool,
}

fn default_host() -> String {
	String::from("localhost")
}

fn default_true() -> bool {
	true
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SwitchServerResponse {
	ok: bool,
	delivered: bool,
	clients_notified: usize,
	host: String,
	port: u16,
	nonce: u64,
}

#[post("/switch-server")]
pub async fn main(
	http_request: HttpRequest,
	body: web::Json<SwitchServerBody>,
	router: web::Data<Arc<Router>>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	trace!("Received request: switch-server");

	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	if body.port == 0 {
		return HttpResponse::BadRequest().json(serde_json::json!({
			"ok": false,
			"error": "Target port must be between 1 and 65535",
		}));
	}

	let norm_host = plugin_target::normalize_host(&body.host);
	let nonce = if let Some(n) = body.nonce {
		n
	} else if body.write_directive {
		match plugin_target::write_target_scoped(
			&norm_host,
			body.port,
			body.place_ids.clone(),
			body.game_id,
			body.place_name.clone(),
			body.from_port,
			body.force,
		) {
			Ok(t) => t.nonce,
			Err(err) => {
				return HttpResponse::InternalServerError().json(serde_json::json!({
					"ok": false,
					"error": err.to_string(),
				}));
			}
		}
	} else {
		0
	};

	let msg = SwitchServer {
		host: norm_host.clone(),
		port: body.port,
		nonce,
		place_ids: body.place_ids.clone(),
		game_id: body.game_id,
		place_name: body.place_name.clone(),
		from_port: body.from_port,
		force: body.force,
	};

	let mut clients_notified = 0usize;
	for core in router.all_cores() {
		if let Ok(count) = core.queue().push_to_role_count(msg.clone(), "edit") {
			clients_notified += count;
		}
	}

	HttpResponse::Ok().json(SwitchServerResponse {
		ok: true,
		delivered: clients_notified > 0,
		clients_notified,
		host: norm_host,
		port: body.port,
		nonce,
	})
}
