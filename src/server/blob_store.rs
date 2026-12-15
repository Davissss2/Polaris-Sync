//! Ephemeral binary blob relay between Roblox Studio (`SerializationService`)
//! and local Polaris CLI/MCP commands (`polaris snapshot create` / `restore`).

use actix_web::{delete, get, post, web, HttpRequest, HttpResponse};
use std::{
	collections::HashMap,
	sync::{Mutex, OnceLock},
	time::{Duration, Instant},
};

use crate::{
	constants::MAX_PAYLOAD_SIZE,
	server::{self, Auth},
};

const MAX_BLOBS: usize = 32;
const BLOB_TTL: Duration = Duration::from_secs(600);

struct BlobEntry {
	data: Vec<u8>,
	created_at: Instant,
}

static BLOB_STORE: OnceLock<Mutex<HashMap<String, BlobEntry>>> = OnceLock::new();

fn store() -> &'static Mutex<HashMap<String, BlobEntry>> {
	BLOB_STORE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn prune_locked(map: &mut HashMap<String, BlobEntry>) {
	let now = Instant::now();
	map.retain(|_, entry| now.duration_since(entry.created_at) < BLOB_TTL);
	while map.len() >= MAX_BLOBS {
		if let Some(oldest_key) = map
			.iter()
			.min_by_key(|(_, e)| e.created_at)
			.map(|(k, _)| k.clone())
		{
			map.remove(&oldest_key);
		} else {
			break;
		}
	}
}

#[post("/snapshot-blob/{id}")]
pub async fn upload_blob(
	http_request: HttpRequest,
	path: web::Path<String>,
	body: web::Bytes,
	auth: web::Data<Auth>,
) -> HttpResponse {
	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}
	if body.len() > MAX_PAYLOAD_SIZE {
		return HttpResponse::PayloadTooLarge().body("Snapshot blob exceeds maximum payload size");
	}
	let id = path.into_inner();
	let len = body.len();
	let mut map = store().lock().unwrap();
	prune_locked(&mut map);
	map.insert(
		id,
		BlobEntry {
			data: body.to_vec(),
			created_at: Instant::now(),
		},
	);
	HttpResponse::Ok().json(serde_json::json!({
		"ok": true,
		"bytes": len,
	}))
}

#[get("/snapshot-blob/{id}")]
pub async fn download_blob(
	http_request: HttpRequest,
	path: web::Path<String>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}
	let id = path.into_inner();
	let mut map = store().lock().unwrap();
	prune_locked(&mut map);
	match map.get(&id) {
		Some(entry) => HttpResponse::Ok()
			.content_type("application/octet-stream")
			.body(entry.data.clone()),
		None => HttpResponse::NotFound().body("Snapshot blob not found or expired"),
	}
}

#[delete("/snapshot-blob/{id}")]
pub async fn delete_blob(
	http_request: HttpRequest,
	path: web::Path<String>,
	auth: web::Data<Auth>,
) -> HttpResponse {
	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}
	let id = path.into_inner();
	let removed = store().lock().unwrap().remove(&id).is_some();
	HttpResponse::Ok().json(serde_json::json!({
		"ok": true,
		"removed": removed,
	}))
}
