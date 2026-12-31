use polaris::{
	core::{
		baseline,
		changes::Changes,
		hash,
		snapshot::{AddedSnapshot, Snapshot},
		Core,
	},
	project::Project,
	server::Server,
};
use rbx_dom_weak::{
	types::{Ref, Variant},
	ustr, HashMapExt, UstrMap,
};
use reqwest::blocking::Client;
use serde_json::{json, Value};
use std::{
	collections::HashMap,
	fs,
	net::TcpListener,
	path::{Path, PathBuf},
	sync::{
		atomic::{AtomicBool, AtomicUsize, Ordering},
		Arc, Mutex,
	},
	thread,
	time::{Duration, Instant},
};

fn free_port() -> u16 {
	let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral port");
	listener.local_addr().unwrap().port()
}

fn wait_for_server(addr: &str) {
	let client = Client::builder().timeout(Duration::from_secs(2)).build().unwrap();
	let deadline = Instant::now() + Duration::from_secs(10);
	while Instant::now() < deadline {
		if let Ok(resp) = client.get(format!("{addr}/status")).send() {
			if resp.status().is_success() {
				return;
			}
		}
		thread::sleep(Duration::from_millis(50));
	}
	panic!("Timed out waiting for test server at {addr}");
}

fn unique_temp_dir(label: &str) -> PathBuf {
	let dir = std::env::temp_dir().join(format!(
		"polaris_{label}_{}_{}",
		std::process::id(),
		uuid::Uuid::new_v4().simple()
	));
	let _ = fs::remove_dir_all(&dir);
	fs::create_dir_all(&dir).unwrap();
	dir
}

fn write_test_project(dir: &Path, name: &str, place_id: u64, game_id: u64) -> PathBuf {
	fs::create_dir_all(dir.join("src/ServerScriptService")).unwrap();
	let proj = dir.join("default.project.json");
	let doc = json!({
		"name": name,
		"gameId": game_id,
		"servePlaceIds": [place_id],
		"tree": {
			"$className": "DataModel",
			"$ignoreUnknownInstances": true,
			"ServerScriptService": {
				"$ignoreUnknownInstances": true,
				"$path": "src/ServerScriptService"
			}
		}
	});
	fs::write(&proj, serde_json::to_string_pretty(&doc).unwrap()).unwrap();
	proj
}

fn post_msgpack<T: serde::Serialize>(client: &Client, url: &str, body: &T) -> reqwest::blocking::Response {
	let bytes = rmp_serde::to_vec_named(body).expect("encode msgpack");
	client
		.post(url)
		.header("Content-Type", "application/msgpack")
		.body(bytes)
		.send()
		.expect("send msgpack request")
}

fn subscribe_edit(client: &Client, addr: &str, client_id: u32, name: &str, place_id: u64, game_id: u64) {
	let resp = post_msgpack(
		client,
		&format!("{addr}/subscribe"),
		&json!({
			"clientId": client_id,
			"name": name,
			"placeId": place_id,
			"gameId": game_id,
			"role": "edit",
			"teamCreate": true,
		}),
	);
	assert!(
		resp.status().is_success(),
		"subscribe failed: {}",
		resp.text().unwrap_or_default()
	);
}

/// Spawns a simulated Studio edit client loop backed by an in-memory map of
/// `instancePath -> source`. Handles `VerifySyncRequest`, `CompileCheckRequest`,
/// `SyncChanges`, and `SyncAckRequest`.
struct MockStudio {
	sources: Arc<Mutex<HashMap<String, String>>>,
	sync_changes_count: Arc<AtomicUsize>,
	stop: Arc<AtomicBool>,
	handle: Option<thread::JoinHandle<()>>,
}

fn rmpv_to_json(val: &rmpv::Value) -> Value {
	match val {
		rmpv::Value::Nil => Value::Null,
		rmpv::Value::Boolean(b) => Value::Bool(*b),
		rmpv::Value::Integer(i) => {
			if let Some(n) = i.as_i64() {
				json!(n)
			} else if let Some(u) = i.as_u64() {
				json!(u)
			} else {
				Value::Null
			}
		}
		rmpv::Value::F32(f) => json!(*f),
		rmpv::Value::F64(f) => json!(*f),
		rmpv::Value::String(s) => Value::String(s.as_str().unwrap_or_default().to_owned()),
		rmpv::Value::Binary(b) => {
			let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
			Value::String(hex)
		}
		rmpv::Value::Array(arr) => Value::Array(arr.iter().map(rmpv_to_json).collect()),
		rmpv::Value::Map(entries) => {
			let mut map = serde_json::Map::new();
			for (k, v) in entries {
				let key = match k {
					rmpv::Value::String(s) => s.as_str().unwrap_or_default().to_owned(),
					other => other.to_string(),
				};
				map.insert(key, rmpv_to_json(v));
			}
			Value::Object(map)
		}
		rmpv::Value::Ext(_, _) => Value::Null,
	}
}

fn decode_msgpack_value(bytes: &[u8]) -> Option<Value> {
	let mut cursor = std::io::Cursor::new(bytes);
	let raw = rmpv::decode::read_value(&mut cursor).ok()?;
	Some(rmpv_to_json(&raw))
}

impl MockStudio {
	fn start(
		addr: &str,
		client_id: u32,
		initial_sources: HashMap<String, String>,
		ref_to_path: HashMap<String, String>,
	) -> Self {
		let sources = Arc::new(Mutex::new(initial_sources));
		let sync_changes_count = Arc::new(AtomicUsize::new(0));
		let stop = Arc::new(AtomicBool::new(false));

		let addr_owned = addr.to_owned();
		let sources_clone = sources.clone();
		let count_clone = sync_changes_count.clone();
		let stop_clone = stop.clone();

		let handle = thread::spawn(move || {
			let pclient = Client::builder().timeout(Duration::from_secs(25)).build().unwrap();
			let mut ref_map = ref_to_path;

			while !stop_clone.load(Ordering::Relaxed) {
				let Ok(resp) = post_msgpack_res(
					&pclient,
					&format!("{addr_owned}/read"),
					&json!({ "clientId": client_id }),
				) else {
					break;
				};
				if !resp.status().is_success() {
					break;
				}
				let Ok(bytes) = resp.bytes() else {
					break;
				};
				if bytes.is_empty() {
					continue;
				}
				let Some(msg) = decode_msgpack_value(&bytes) else {
					continue;
				};
				if msg.is_null() {
					continue;
				}

				if let Some(verify) = msg.get("VerifySyncRequest") {
					let req_id = verify["requestId"].as_str().unwrap().to_owned();
					let scripts = verify["scripts"].as_array().cloned().unwrap_or_default();
					let map = sources_clone.lock().unwrap();
					let mut mismatched = Vec::new();
					for entry in &scripts {
						let path = entry["path"].as_str().unwrap_or("");
						let file = entry["file"].as_str().unwrap_or("");
						let disk_hash = entry["diskHash"].as_str().unwrap_or("");
						match map.get(path) {
							None => {
								mismatched.push(json!({
									"file": file,
									"path": path,
									"reason": "missing_in_studio",
									"diskHash": disk_hash,
								}));
							}
							Some(src) => {
								let studio_hash = hash::sha256_source(src);
								if studio_hash != disk_hash {
									mismatched.push(json!({
										"file": file,
										"path": path,
										"reason": "hash_mismatch",
										"diskHash": disk_hash,
										"studioHash": studio_hash,
									}));
								}
							}
						}
					}
					let in_sync = mismatched.is_empty();
					let _ = pclient
						.post(format!("{addr_owned}/rpc/result"))
						.json(&json!({
							"clientId": client_id,
							"requestId": req_id,
							"ok": true,
							"acknowledged": true,
							"inSync": in_sync,
							"checkedScripts": scripts.len(),
							"mismatched": mismatched,
							"compileErrors": [],
						}))
						.send();
				} else if let Some(cc) = msg.get("CompileCheckRequest") {
					let req_id = cc["requestId"].as_str().unwrap().to_owned();
					let _ = pclient
						.post(format!("{addr_owned}/rpc/result"))
						.json(&json!({
							"clientId": client_id,
							"requestId": req_id,
							"ok": true,
							"compileErrors": [],
						}))
						.send();
				} else if let Some(sync) = msg.get("SyncChanges") {
					count_clone.fetch_add(1, Ordering::SeqCst);
					let mut map = sources_clone.lock().unwrap();
					if let Some(adds) = sync.get("additions").and_then(Value::as_array) {
						for a in adds {
							if let (Some(name), Some(src)) = (
								a.get("name").and_then(Value::as_str),
								a.get("properties")
									.and_then(|p| p.get("Source"))
									.and_then(|s| s.get("String").or(Some(s)))
									.and_then(Value::as_str),
							) {
								let path = format!("ServerScriptService.{name}");
								map.insert(path.clone(), src.to_owned());
								if let Some(id_val) = a.get("id") {
									ref_map.insert(id_val.to_string(), path);
								}
							}
						}
					}
					if let Some(upds) = sync.get("updates").and_then(Value::as_array) {
						for u in upds {
							let src_opt = u
								.get("properties")
								.and_then(|p| p.get("Source"))
								.and_then(|s| s.get("String").or(Some(s)))
								.and_then(Value::as_str);
							if let Some(src) = src_opt {
								let id_key = u.get("id").map(ToString::to_string).unwrap_or_default();
								if let Some(path) = ref_map.get(&id_key) {
									map.insert(path.clone(), src.to_owned());
								} else if map.len() == 1 {
									// Single-script fallback when msgpack ref encoding varies
									let only_key = map.keys().next().cloned().unwrap();
									map.insert(only_key, src.to_owned());
								}
							}
						}
					}
				} else if let Some(inspect) = msg.get("InspectFileRequest") {
					let req_id = inspect["requestId"].as_str().unwrap().to_owned();
					let map = sources_clone.lock().unwrap();
					let id_key = inspect.get("instanceId").map(ToString::to_string).unwrap_or_default();
					let src = ref_map
						.get(&id_key)
						.and_then(|p| map.get(p))
						.or_else(|| if map.len() == 1 { map.values().next() } else { None })
						.cloned();
					let _ = pclient
						.post(format!("{addr_owned}/rpc/result"))
						.json(&json!({
							"clientId": client_id,
							"requestId": req_id,
							"ok": true,
							"exists": src.is_some(),
							"source": src,
						}))
						.send();
				} else if let Some(ack) = msg.get("SyncAckRequest") {
					let req_id = ack["requestId"].as_str().unwrap().to_owned();
					let _ = pclient
						.post(format!("{addr_owned}/rpc/result"))
						.json(&json!({
							"clientId": client_id,
							"requestId": req_id,
							"ok": true,
							"acknowledged": true,
						}))
						.send();
				}
			}
		});

		Self {
			sources,
			sync_changes_count,
			stop,
			handle: Some(handle),
		}
	}

	fn shutdown(mut self, addr: &str, client_id: u32) {
		self.stop.store(true, Ordering::SeqCst);
		let client = Client::builder().timeout(Duration::from_secs(2)).build().unwrap();
		let _ = post_msgpack_res(
			&client,
			&format!("{addr}/unsubscribe"),
			&json!({ "clientId": client_id }),
		);
		if let Some(h) = self.handle.take() {
			let _ = h.join();
		}
	}
}

fn post_msgpack_res<T: serde::Serialize>(
	client: &Client,
	url: &str,
	body: &T,
) -> Result<reqwest::blocking::Response, reqwest::Error> {
	let bytes = rmp_serde::to_vec_named(body).expect("encode msgpack");
	client
		.post(url)
		.header("Content-Type", "application/msgpack")
		.body(bytes)
		.send()
}

#[test]
fn push_aborts_on_remote_studio_drift_without_mutating_studio_and_force_overwrite_succeeds() {
	let dir = unique_temp_dir("drift_push");
	let proj_path = write_test_project(&dir, "DriftGame", 900101, 900202);
	let main_file = dir.join("src/ServerScriptService/Main.server.luau");
	let v1 = "local VERSION = 1\nprint(VERSION)\n";
	fs::write(&main_file, v1).unwrap();

	let project = Project::load(&proj_path).unwrap();
	let core = Arc::new(Core::new_with_options(project, false, true, true).unwrap());
	core.consent().set_auto_accept(true);

	// Seed baseline matching v1 (as if last pull/push succeeded at v1)
	let mut base = baseline::SyncBaseline::new("pull", Some(900101));
	base.upsert(
		"src/ServerScriptService/Main.server.luau",
		Some("ServerScriptService.Main"),
		&hash::sha256_source(v1),
	);
	baseline::save(&dir, &base).unwrap();

	let port = free_port();
	let addr = format!("http://127.0.0.1:{port}");
	let core_srv = core.clone();
	thread::spawn(move || {
		let server = Server::new(core_srv, "127.0.0.1", port, None);
		let _ = server.start();
	});
	wait_for_server(&addr);

	let client = Client::builder().timeout(Duration::from_secs(15)).build().unwrap();
	let client_id = 4001;
	subscribe_edit(&client, &addr, client_id, "DriftGame", 900101, 900202);

	// Teammate edited Studio to v_team while developer edited local disk to v_local
	let v_team = "local VERSION = 99 -- teammate edit in Studio\nprint(VERSION)\n";
	let v_local = "local VERSION = 2 -- local edit on disk\nprint(VERSION)\n";
	fs::write(&main_file, v_local).unwrap();

	let mut studio_sources = HashMap::new();
	studio_sources.insert(String::from("ServerScriptService.Main"), v_team.to_owned());
	let studio = MockStudio::start(&addr, client_id, studio_sources, HashMap::new());

	// 1. Default push (failOnRemoteDrift=true) MUST abort with REMOTE_STUDIO_DRIFT without mutating Studio
	let resp = client
		.post(format!("{addr}/push"))
		.json(&json!({
			"scriptsOnly": true,
			"validate": true,
			"timeoutMs": 10_000,
		}))
		.send()
		.unwrap();
	assert_eq!(resp.status().as_u16(), 409);
	let body: Value = resp.json().unwrap();
	assert_eq!(body["ok"], Value::Bool(false));
	assert_eq!(body["errorCode"], json!("REMOTE_STUDIO_DRIFT"));
	let drifted = body["driftedScripts"].as_array().expect("driftedScripts array");
	assert_eq!(drifted.len(), 1);
	assert_eq!(drifted[0]["file"], json!("src/ServerScriptService/Main.server.luau"));
	assert_eq!(drifted[0]["instancePath"], json!("ServerScriptService.Main"));
	assert_eq!(drifted[0]["studioSha"], json!(hash::sha256_source(v_team)));
	assert_eq!(drifted[0]["diskSha"], json!(hash::sha256_source(v_local)));
	assert_eq!(drifted[0]["baselineSha"], json!(hash::sha256_source(v1)));
	assert_eq!(
		studio.sync_changes_count.load(Ordering::SeqCst),
		0,
		"Studio must NOT be mutated on REMOTE_STUDIO_DRIFT"
	);
	assert_eq!(
		studio.sources.lock().unwrap().get("ServerScriptService.Main").unwrap(),
		v_team
	);

	// 2. Opt-out with forceOverwrite=true MUST push v_local to Studio and advance baseline
	let force_resp = client
		.post(format!("{addr}/push"))
		.json(&json!({
			"scriptsOnly": true,
			"validate": true,
			"forceOverwrite": true,
			"timeoutMs": 10_000,
		}))
		.send()
		.unwrap();
	assert!(force_resp.status().is_success());
	let force_body: Value = force_resp.json().unwrap();
	assert_eq!(force_body["ok"], Value::Bool(true), "force push failed: {force_body}");
	assert_eq!(force_body["inSync"], Value::Bool(true));
	assert!(studio.sync_changes_count.load(Ordering::SeqCst) >= 1);
	assert_eq!(
		studio.sources.lock().unwrap().get("ServerScriptService.Main").unwrap(),
		v_local
	);

	let updated_base = baseline::load(&dir).expect("baseline saved after push");
	assert_eq!(
		updated_base.get_sha("src/ServerScriptService/Main.server.luau"),
		Some(hash::sha256_source(v_local).as_str())
	);

	studio.shutdown(&addr, client_id);
	let _ = fs::remove_dir_all(&dir);
}

#[test]
fn serve_details_enforces_studio_first_and_pull_records_baseline() {
	let dir = unique_temp_dir("studio_first_pull");
	let proj_path = write_test_project(&dir, "StudioFirstGame", 910101, 910202);

	let project = Project::load(&proj_path).unwrap();
	let core = Arc::new(Core::new_with_options(project, false, true, true).unwrap());
	core.consent().set_auto_accept(true);

	let port = free_port();
	let addr = format!("http://127.0.0.1:{port}");
	let core_srv = core.clone();
	thread::spawn(move || {
		let server = Server::new(core_srv, "127.0.0.1", port, None);
		let _ = server.start();
	});
	wait_for_server(&addr);

	let client = Client::builder().timeout(Duration::from_secs(15)).build().unwrap();

	// Before pull: no baseline, default initialSyncMode = "none" (never pushes disk->Studio), requiresInitialPull = true in --scripts-only
	let details_bytes = client
		.get(format!("{addr}/details?placeId=910101&gameId=910202"))
		.send()
		.unwrap()
		.bytes()
		.unwrap();
	let details = decode_msgpack_value(&details_bytes).expect("decode details msgpack");
	assert_eq!(details["initialSyncMode"], json!("none"));
	assert_eq!(details["hasBaseline"], json!(false));
	assert_eq!(details["requiresInitialPull"], json!(true));

	let status_before: Value = client.get(format!("{addr}/status")).send().unwrap().json().unwrap();
	assert_eq!(status_before["initialSyncMode"], json!("none"));
	assert_eq!(status_before["hasBaseline"], json!(false));
	assert_eq!(status_before["requiresInitialPull"], json!(true));

	let client_id = 4002;
	subscribe_edit(&client, &addr, client_id, "StudioFirstGame", 910101, 910202);

	#[derive(serde::Serialize)]
	#[serde(rename_all = "camelCase")]
	struct SnapshotReq {
		instance: Ref,
		client_id: u32,
	}
	let snap_resp = post_msgpack(
		&client,
		&format!("{addr}/snapshot"),
		&SnapshotReq {
			instance: Ref::none(),
			client_id,
		},
	);
	assert!(snap_resp.status().is_success(), "snapshot failed");
	let root_snap: AddedSnapshot = rmp_serde::from_slice(&snap_resp.bytes().unwrap()).unwrap();
	let sss_ref = root_snap
		.children
		.iter()
		.find(|c| c.name == "ServerScriptService")
		.unwrap()
		.id;

	let pulled_source = "print('pulled from studio')\n";
	let mut props = UstrMap::new();
	props.insert(ustr("Source"), Variant::String(pulled_source.to_owned()));
	let added = Snapshot::new()
		.with_id(Ref::new())
		.with_name("Boot")
		.with_class("Script")
		.with_properties(props)
		.as_new(sss_ref);

	let plugin_addr = addr.clone();
	let plugin_handle = thread::spawn(move || {
		let pclient = Client::builder().timeout(Duration::from_secs(10)).build().unwrap();
		let read = post_msgpack(
			&pclient,
			&format!("{plugin_addr}/read"),
			&json!({ "clientId": client_id }),
		);
		let msg: Value = rmp_serde::from_slice(&read.bytes().unwrap()).unwrap();
		let req_id = msg["PullRequest"]["requestId"].as_str().unwrap().to_owned();

		#[derive(serde::Serialize)]
		#[serde(rename_all = "camelCase")]
		struct WriteReq {
			client_id: u32,
			changes: Changes,
			force: bool,
		}
		let mut changes = Changes::new();
		changes.additions.push(added);
		let write_resp = post_msgpack(
			&pclient,
			&format!("{plugin_addr}/write"),
			&WriteReq {
				client_id,
				changes,
				force: true,
			},
		);
		assert!(
			write_resp.status().is_success(),
			"write failed: {}",
			write_resp.text().unwrap_or_default()
		);

		pclient
			.post(format!("{plugin_addr}/rpc/result"))
			.json(&json!({
				"clientId": client_id,
				"requestId": req_id,
				"ok": true,
				"dryRun": false,
				"additions": 1,
				"updates": 0,
				"removals": 0,
			}))
			.send()
			.unwrap();
	});

	let pull_res: Value = client
		.post(format!("{addr}/pull"))
		.json(&json!({ "scriptsOnly": true, "dryRun": false, "timeoutMs": 10_000 }))
		.send()
		.unwrap()
		.json()
		.unwrap();
	plugin_handle.join().unwrap();
	assert_eq!(pull_res["ok"], Value::Bool(true), "pull failed: {pull_res}");

	// Baseline file must now exist with exact SHA-256 of pulled script
	let saved = baseline::load(&dir).expect("pull must write .polaris/sync-baseline.json");
	assert_eq!(
		saved.get_sha("src/ServerScriptService/Boot.server.luau"),
		Some(hash::sha256_source(pulled_source).as_str())
	);

	// Now details/status report hasBaseline = true, requiresInitialPull = false
	let status_after: Value = client.get(format!("{addr}/status")).send().unwrap().json().unwrap();
	assert_eq!(status_after["hasBaseline"], json!(true));
	assert_eq!(status_after["requiresInitialPull"], json!(false));

	let _ = fs::remove_dir_all(&dir);
}

#[test]
fn serve_watcher_blocks_drifted_studio_edit_and_allows_clean_baseline_edit() {
	let dir = unique_temp_dir("watcher_drift");
	let proj_path = write_test_project(&dir, "WatcherGame", 920101, 920202);
	let main_file = dir.join("src/ServerScriptService/Main.server.luau");
	let v1 = "local X = 1\n";
	fs::write(&main_file, v1).unwrap();

	// Seed baseline = v1
	let mut base = baseline::SyncBaseline::new("pull", Some(920101));
	base.upsert(
		"src/ServerScriptService/Main.server.luau",
		Some("ServerScriptService.Main"),
		&hash::sha256_source(v1),
	);
	baseline::save(&dir, &base).unwrap();

	let project = Project::load(&proj_path).unwrap();
	let core = Arc::new(Core::new_with_options(project, true, true, true).unwrap());
	core.consent().set_auto_accept(true);

	let port = free_port();
	let addr = format!("http://127.0.0.1:{port}");
	let core_srv = core.clone();
	thread::spawn(move || {
		let server = Server::new(core_srv, "127.0.0.1", port, None);
		let _ = server.start();
	});
	wait_for_server(&addr);

	let client = Client::builder().timeout(Duration::from_secs(15)).build().unwrap();
	let client_id = 4003;
	subscribe_edit(&client, &addr, client_id, "WatcherGame", 920101, 920202);

	// Studio has teammate edit v_team (!= baseline v1)
	let v_team = "local X = 777 -- teammate\n";
	let mut studio_sources = HashMap::new();
	studio_sources.insert(String::from("ServerScriptService.Main"), v_team.to_owned());
	let studio = MockStudio::start(&addr, client_id, studio_sources, HashMap::new());

	// Wait past VfsDebouncer's initial SYNCBACK_DEBOUNCE_TIME (300ms) so OS file events are delivered
	thread::sleep(Duration::from_millis(450));

	// 1. Trigger watcher edit on disk while Studio != baseline -> MUST be blocked
	fs::write(&main_file, "local X = 2\n").unwrap();
	let deadline = Instant::now() + Duration::from_secs(5);
	let mut blocked = false;
	while Instant::now() < deadline {
		let st: Value = client.get(format!("{addr}/status")).send().unwrap().json().unwrap();
		if st
			.get("watcherDriftBlocks")
			.and_then(Value::as_array)
			.is_some_and(|arr| !arr.is_empty())
		{
			blocked = true;
			break;
		}
		thread::sleep(Duration::from_millis(100));
	}
	assert!(blocked, "expected watcher to record drift block in /status");
	assert_eq!(
		studio.sync_changes_count.load(Ordering::SeqCst),
		0,
		"watcher must NOT push SyncChanges when Studio SHA != baseline SHA"
	);
	assert_eq!(
		studio.sources.lock().unwrap().get("ServerScriptService.Main").unwrap(),
		v_team
	);

	// 2. Align baseline to Studio's current SHA (v_team) -> next watcher edit MUST succeed
	let mut aligned_base = baseline::SyncBaseline::new("pull", Some(920101));
	aligned_base.upsert(
		"src/ServerScriptService/Main.server.luau",
		Some("ServerScriptService.Main"),
		&hash::sha256_source(v_team),
	);
	baseline::save(&dir, &aligned_base).unwrap();

	let v_local_ok = "local X = 3\n";
	fs::write(&main_file, v_local_ok).unwrap();

	let deadline2 = Instant::now() + Duration::from_secs(5);
	while Instant::now() < deadline2 {
		if studio.sync_changes_count.load(Ordering::SeqCst) >= 1 {
			break;
		}
		thread::sleep(Duration::from_millis(100));
	}
	assert!(
		studio.sync_changes_count.load(Ordering::SeqCst) >= 1,
		"watcher should push when Studio SHA == baseline SHA"
	);
	assert_eq!(
		studio.sources.lock().unwrap().get("ServerScriptService.Main").unwrap(),
		v_local_ok
	);

	// Baseline should advance automatically to v_local_ok
	let deadline3 = Instant::now() + Duration::from_secs(3);
	let expected_sha = hash::sha256_source(v_local_ok);
	let mut baseline_updated = false;
	while Instant::now() < deadline3 {
		if baseline::load(&dir)
			.and_then(|b| b.get_sha("src/ServerScriptService/Main.server.luau").map(str::to_owned))
			.as_deref()
			== Some(expected_sha.as_str())
		{
			baseline_updated = true;
			break;
		}
		thread::sleep(Duration::from_millis(50));
	}
	assert!(baseline_updated, "watcher push should advance sync baseline");

	studio.shutdown(&addr, client_id);
	let _ = fs::remove_dir_all(&dir);
}

#[test]
fn diff_scripts_only_returns_structured_changes_with_all_three_kinds() {
	let dir = unique_temp_dir("diff_structured");
	let proj_path = write_test_project(&dir, "DiffGame", 930101, 930202);

	let mod_disk = "local M = 'disk_v2'\n";
	let mod_base = "local M = 'base_v1'\n";
	let mod_studio = "local M = 'studio_v3'\n";
	let disk_only_src = "local D = 'new_local'\n";
	let studio_only_src = "local S = 'remote_only'\n";
	let studio_only_base = "local S = 'old_deleted_on_disk'\n";

	fs::write(dir.join("src/ServerScriptService/Modified.server.luau"), mod_disk).unwrap();
	fs::write(dir.join("src/ServerScriptService/DiskOnly.server.luau"), disk_only_src).unwrap();

	let mut base = baseline::SyncBaseline::new("pull", Some(930101));
	base.upsert(
		"src/ServerScriptService/Modified.server.luau",
		Some("ServerScriptService.Modified"),
		&hash::sha256_source(mod_base),
	);
	base.upsert(
		"src/ServerScriptService/StudioOnly.server.luau",
		Some("ServerScriptService.StudioOnly"),
		&hash::sha256_source(studio_only_base),
	);
	baseline::save(&dir, &base).unwrap();

	let project = Project::load(&proj_path).unwrap();
	let core = Arc::new(Core::new_with_options(project, false, true, true).unwrap());
	core.consent().set_auto_accept(true);

	let port = free_port();
	let addr = format!("http://127.0.0.1:{port}");
	let core_srv = core.clone();
	thread::spawn(move || {
		let server = Server::new(core_srv, "127.0.0.1", port, None);
		let _ = server.start();
	});
	wait_for_server(&addr);

	let client = Client::builder().timeout(Duration::from_secs(15)).build().unwrap();
	let client_id = 4004;
	subscribe_edit(&client, &addr, client_id, "DiffGame", 930101, 930202);

	let mod_studio_sha = hash::sha256_source(mod_studio);
	let studio_only_sha = hash::sha256_source(studio_only_src);
	let plugin_addr = addr.clone();
	let mod_studio_sha_clone = mod_studio_sha.clone();
	let studio_only_sha_clone = studio_only_sha.clone();

	let plugin_handle = thread::spawn(move || {
		let pclient = Client::builder().timeout(Duration::from_secs(10)).build().unwrap();
		let read = post_msgpack(
			&pclient,
			&format!("{plugin_addr}/read"),
			&json!({ "clientId": client_id }),
		);
		let msg: Value = rmp_serde::from_slice(&read.bytes().unwrap()).unwrap();
		let req_id = msg["DiffRequest"]["requestId"].as_str().unwrap().to_owned();

		pclient
			.post(format!("{plugin_addr}/rpc/result"))
			.json(&json!({
				"clientId": client_id,
				"requestId": req_id,
				"ok": true,
				"studioDiffV2": true,
				"additions": [{
					"kind": "add",
					"name": "DiskOnly",
					"className": "Script",
					"path": "ServerScriptService.DiskOnly",
					"properties": []
				}],
				"updates": [{
					"kind": "update",
					"name": "Modified",
					"className": "Script",
					"path": "ServerScriptService.Modified",
					"properties": ["Source"],
					"studioSha": mod_studio_sha_clone
				}],
				"removals": [{
					"kind": "remove",
					"name": "StudioOnly",
					"className": "Script",
					"path": "ServerScriptService.StudioOnly",
					"properties": [],
					"studioSha": studio_only_sha_clone
				}]
			}))
			.send()
			.unwrap();
	});

	let diff_res: Value = client
		.post(format!("{addr}/diff"))
		.json(&json!({
			"scriptsOnly": true,
			"includeVisual": false,
			"timeoutMs": 10_000,
		}))
		.send()
		.unwrap()
		.json()
		.unwrap();
	plugin_handle.join().unwrap();

	assert_eq!(diff_res["ok"], Value::Bool(true), "diff failed: {diff_res}");
	let changes = diff_res["changes"].as_array().expect("structured changes array");
	assert_eq!(changes.len(), 3, "expected 3 structured changes: {diff_res}");

	// Sorted deterministically by instancePath: DiskOnly, Modified, StudioOnly
	assert_eq!(changes[0]["kind"], json!("disk_only"));
	assert_eq!(changes[0]["file"], json!("src/ServerScriptService/DiskOnly.server.luau"));
	assert_eq!(changes[0]["instancePath"], json!("ServerScriptService.DiskOnly"));
	assert_eq!(changes[0]["studioSha"], Value::Null);
	assert_eq!(changes[0]["diskSha"], json!(hash::sha256_source(disk_only_src)));
	assert_eq!(changes[0]["baselineSha"], Value::Null);

	assert_eq!(changes[1]["kind"], json!("modified"));
	assert_eq!(changes[1]["file"], json!("src/ServerScriptService/Modified.server.luau"));
	assert_eq!(changes[1]["instancePath"], json!("ServerScriptService.Modified"));
	assert_eq!(changes[1]["studioSha"], json!(mod_studio_sha));
	assert_eq!(changes[1]["diskSha"], json!(hash::sha256_source(mod_disk)));
	assert_eq!(changes[1]["baselineSha"], json!(hash::sha256_source(mod_base)));

	assert_eq!(changes[2]["kind"], json!("studio_only"));
	assert_eq!(changes[2]["file"], json!("src/ServerScriptService/StudioOnly.server.luau"));
	assert_eq!(changes[2]["instancePath"], json!("ServerScriptService.StudioOnly"));
	assert_eq!(changes[2]["studioSha"], json!(studio_only_sha));
	assert_eq!(changes[2]["diskSha"], Value::Null);
	assert_eq!(changes[2]["baselineSha"], json!(hash::sha256_source(studio_only_base)));

	let _ = fs::remove_dir_all(&dir);
}

#[test]
fn sync_files_aborts_on_remote_drift_even_with_force_true_and_allows_force_overwrite() {
	let dir = unique_temp_dir("drift_sync_files");
	let proj_path = write_test_project(&dir, "SyncFilesGame", 940101, 940202);
	let script_rel = "src/ServerScriptService/Main.server.luau";
	let script_path = dir.join(script_rel);

	let base_src = "local v = 'base_v1'\n";
	let disk_src = "local v = 'stale_local_v2'\n";
	let studio_src = "local v = 'newer_studio_v3'\n";

	fs::write(&script_path, disk_src).unwrap();

	let mut base = baseline::SyncBaseline::new("pull", Some(940101));
	base.upsert(script_rel, Some("ServerScriptService.Main"), &hash::sha256_source(base_src));
	baseline::save(&dir, &base).unwrap();

	let project = Project::load(&proj_path).unwrap();
	let core = Arc::new(Core::new_with_options(project, false, true, true).unwrap());
	core.consent().set_auto_accept(true);

	let port = free_port();
	let addr = format!("http://127.0.0.1:{port}");
	let core_srv = core.clone();
	thread::spawn(move || {
		let server = Server::new(core_srv, "127.0.0.1", port, None);
		let _ = server.start();
	});
	wait_for_server(&addr);

	let client = Client::builder().timeout(Duration::from_secs(15)).build().unwrap();
	let client_id = 5001;
	subscribe_edit(&client, &addr, client_id, "SyncFilesGame", 940101, 940202);

	let mut studio_sources = HashMap::new();
	studio_sources.insert(String::from("ServerScriptService.Main"), studio_src.to_owned());
	let studio = MockStudio::start(&addr, client_id, studio_sources, HashMap::new());

	// 1. Default batch sync-files (even with force=true!) MUST abort with 409 REMOTE_STUDIO_DRIFT
	let resp = client
		.post(format!("{addr}/sync-files"))
		.json(&json!({
			"files": [script_rel],
			"direction": "push",
			"force": true,
			"validate": true,
			"timeoutMs": 10_000,
		}))
		.send()
		.unwrap();
	assert_eq!(resp.status().as_u16(), 409, "expected 409 Conflict on drifted sync-files");
	let body: Value = resp.json().unwrap();
	assert_eq!(body["ok"], Value::Bool(false));
	assert_eq!(body["errorCode"], json!("REMOTE_STUDIO_DRIFT"));
	assert_eq!(body["drift"], Value::Bool(true));
	assert_eq!(body["driftedScripts"].as_array().unwrap().len(), 1);
	assert_eq!(
		studio.sync_changes_count.load(Ordering::SeqCst),
		0,
		"Studio must NOT be mutated when sync-files detects REMOTE_STUDIO_DRIFT"
	);
	assert_eq!(
		studio.sources.lock().unwrap().get("ServerScriptService.Main").unwrap(),
		studio_src
	);

	// 2. Explicit forceOverwrite=true succeeds and updates Studio + baseline
	let resp2 = client
		.post(format!("{addr}/sync-files"))
		.json(&json!({
			"files": [script_rel],
			"direction": "push",
			"force": true,
			"forceOverwrite": true,
			"validate": true,
			"timeoutMs": 10_000,
		}))
		.send()
		.unwrap();
	assert!(resp2.status().is_success(), "forceOverwrite sync-files should succeed");
	let body2: Value = resp2.json().unwrap();
	assert_eq!(body2["ok"], Value::Bool(true));
	assert_eq!(
		studio.sources.lock().unwrap().get("ServerScriptService.Main").unwrap(),
		disk_src
	);

	studio.shutdown(&addr, client_id);
	let _ = fs::remove_dir_all(&dir);
}

#[test]
fn push_and_sync_files_fail_closed_when_studio_verify_times_out() {
	let dir = unique_temp_dir("drift_fail_closed");
	let proj_path = write_test_project(&dir, "FailClosedGame", 950101, 950202);
	let script_rel = "src/ServerScriptService/Main.server.luau";
	let disk_src = "local v = 'local_edit'\n";
	fs::write(dir.join(script_rel), disk_src).unwrap();

	let project = Project::load(&proj_path).unwrap();
	let core = Arc::new(Core::new_with_options(project, false, true, true).unwrap());
	core.consent().set_auto_accept(true);

	let port = free_port();
	let addr = format!("http://127.0.0.1:{port}");
	let core_srv = core.clone();
	thread::spawn(move || {
		let server = Server::new(core_srv, "127.0.0.1", port, None);
		let _ = server.start();
	});
	wait_for_server(&addr);

	let client = Client::builder().timeout(Duration::from_secs(15)).build().unwrap();
	let client_id = 5002;
	// Subscribed Studio client that never answers VerifySyncRequest (simulates timeout / hung Studio)
	subscribe_edit(&client, &addr, client_id, "FailClosedGame", 950101, 950202);

	let push_resp = client
		.post(format!("{addr}/push"))
		.json(&json!({
			"scriptsOnly": true,
			"validate": true,
			"timeoutMs": 600,
		}))
		.send()
		.unwrap();
	assert_eq!(push_resp.status().as_u16(), 503, "push must fail closed on verify timeout");
	let push_body: Value = push_resp.json().unwrap();
	assert_eq!(push_body["ok"], Value::Bool(false));
	assert_eq!(push_body["errorCode"], json!("REMOTE_DRIFT_CHECK_FAILED"));

	let batch_resp = client
		.post(format!("{addr}/sync-files"))
		.json(&json!({
			"files": [script_rel],
			"direction": "push",
			"validate": true,
			"timeoutMs": 600,
		}))
		.send()
		.unwrap();
	assert_eq!(batch_resp.status().as_u16(), 503, "sync-files must fail closed on verify timeout");
	let batch_body: Value = batch_resp.json().unwrap();
	assert_eq!(batch_body["ok"], Value::Bool(false));
	assert_eq!(batch_body["errorCode"], json!("REMOTE_DRIFT_CHECK_FAILED"));

	let _ = fs::remove_dir_all(&dir);
}

#[test]
fn sync_file_aborts_on_remote_drift_in_push_and_auto_without_mutating_studio() {
	let dir = unique_temp_dir("drift_sync_file");
	let proj_path = write_test_project(&dir, "SyncFileGame", 960101, 960202);
	let script_rel = "src/ServerScriptService/Main.server.luau";
	let script_path = dir.join(script_rel);

	let disk_src = "local v = 'stale_disk'\n";
	let studio_src = "local v = 'newer_studio'\n";
	fs::write(&script_path, disk_src).unwrap();

	let project = Project::load(&proj_path).unwrap();
	let core = Arc::new(Core::new_with_options(project, false, true, true).unwrap());
	core.consent().set_auto_accept(true);

	let port = free_port();
	let addr = format!("http://127.0.0.1:{port}");
	let core_srv = core.clone();
	thread::spawn(move || {
		let server = Server::new(core_srv, "127.0.0.1", port, None);
		let _ = server.start();
	});
	wait_for_server(&addr);

	let client = Client::builder().timeout(Duration::from_secs(15)).build().unwrap();
	let client_id = 5003;
	subscribe_edit(&client, &addr, client_id, "SyncFileGame", 960101, 960202);

	let mut studio_sources = HashMap::new();
	studio_sources.insert(String::from("ServerScriptService.Main"), studio_src.to_owned());
	let studio = MockStudio::start(&addr, client_id, studio_sources, HashMap::new());

	// 1. Without baseline, push MUST block with 409 REMOTE_STUDIO_DRIFT
	let resp_push = client
		.post(format!("{addr}/sync-file"))
		.json(&json!({
			"path": script_rel,
			"direction": "push",
			"validate": true,
			"timeoutMs": 10_000,
		}))
		.send()
		.unwrap();
	assert_eq!(resp_push.status().as_u16(), 409);
	let body_push: Value = resp_push.json().unwrap();
	assert_eq!(body_push["errorCode"], json!("REMOTE_STUDIO_DRIFT"));
	assert_eq!(studio.sync_changes_count.load(Ordering::SeqCst), 0);

	// 2. Without baseline, auto MUST ALSO block instead of guessing and overwriting Studio
	let resp_auto = client
		.post(format!("{addr}/sync-file"))
		.json(&json!({
			"path": script_rel,
			"direction": "auto",
			"validate": true,
			"timeoutMs": 10_000,
		}))
		.send()
		.unwrap();
	assert_eq!(resp_auto.status().as_u16(), 409);
	let body_auto: Value = resp_auto.json().unwrap();
	assert_eq!(body_auto["errorCode"], json!("REMOTE_STUDIO_DRIFT"));
	assert_eq!(studio.sync_changes_count.load(Ordering::SeqCst), 0);
	assert_eq!(
		studio.sources.lock().unwrap().get("ServerScriptService.Main").unwrap(),
		studio_src
	);

	// 3. After recording matching baseline (Studio untouched since baseline), push succeeds
	let mut base = baseline::SyncBaseline::new("pull", Some(960101));
	base.upsert(script_rel, Some("ServerScriptService.Main"), &hash::sha256_source(studio_src));
	baseline::save(&dir, &base).unwrap();

	let resp_ok = client
		.post(format!("{addr}/sync-file"))
		.json(&json!({
			"path": script_rel,
			"direction": "push",
			"validate": true,
			"timeoutMs": 10_000,
		}))
		.send()
		.unwrap();
	assert!(resp_ok.status().is_success(), "clean push against matching baseline should succeed");
	assert_eq!(
		studio.sources.lock().unwrap().get("ServerScriptService.Main").unwrap(),
		disk_src
	);

	studio.shutdown(&addr, client_id);
	let _ = fs::remove_dir_all(&dir);
}
