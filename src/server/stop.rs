use actix_web::{post, web::Data, HttpRequest, HttpResponse};
use log::{info, trace};
use std::{process, thread, time::Duration};

use crate::{
	server::{self, Auth},
	sessions, util,
};

#[post("/stop")]
pub async fn main(http_request: HttpRequest, auth: Data<Auth>) -> HttpResponse {
	trace!("Received request: stop");

	if let Some(response) = server::unauthorized(&http_request, &auth) {
		return response;
	}

	info!("Stopping Polaris!");

	let pid = process::id();
	let _ = sessions::remove_by_pid(pid);

	// Delay termination briefly so the HTTP 200 acknowledgement flushes cleanly.
	thread::spawn(move || {
		thread::sleep(Duration::from_millis(60));
		util::kill_process(pid);
		process::exit(0);
	});

	HttpResponse::Ok().body("Polaris stopped successfully")
}
