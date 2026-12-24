use polaris::{
	core::{
		changes::Changes,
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
	fs,
	net::TcpListener,
	path::{Path, PathBuf},
	sync::Arc,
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

fn write_base_game(dir: &Path, name: &str, place_id: u64, game_id: u64) -> PathBuf {
	fs::create_dir_all(dir.join("src/ServerScriptService")).unwrap();
	fs::create_dir_all(dir.join("src/ReplicatedStorage")).unwrap();
	let proj = dir.join("default.project.json");
	let doc = json!({
		"name": name,
		"gameId": game_id,
		"servePlaceIds": [place_id],
		"tree": {
			"$className": "DataModel",
			"$ignoreUnknownInstances": true,
			"ReplicatedStorage": {
				"$ignoreUnknownInstances": true,
				"$path": "src/ReplicatedStorage"
			},
			"ServerScriptService": {
				"$ignoreUnknownInstances": true,
				"$path": "src/ServerScriptService"
			}
		}
	});
	fs::write(&proj, serde_json::to_string_pretty(&doc).unwrap()).unwrap();
	proj
}

fn write_nested_path_game(dir: &Path, name: &str, place_id: u64, game_id: u64) -> PathBuf {
	fs::create_dir_all(dir.join("src/ReplicatedStorage/Modules")).unwrap();
	fs::create_dir_all(dir.join("src/ReplicatedStorage/Shared")).unwrap();
	fs::create_dir_all(dir.join("src/ServerScriptService/Server")).unwrap();
	fs::create_dir_all(dir.join("src/StarterPlayer/StarterPlayerScripts/Client")).unwrap();

	let proj = dir.join("default.project.json");
	let doc = json!({
		"name": name,
		"gameId": game_id,
		"servePlaceIds": [place_id],
		"tree": {
			"$className": "DataModel",
			"$ignoreUnknownInstances": true,
			"ReplicatedStorage": {
				"$className": "ReplicatedStorage",
				"$ignoreUnknownInstances": true,
				"Modules": {
					"$path": "src/ReplicatedStorage/Modules"
				},
				"Shared": {
					"$path": "src/ReplicatedStorage/Shared"
				}
			},
			"ServerScriptService": {
				"$className": "ServerScriptService",
				"$ignoreUnknownInstances": true,
				"Server": {
					"$path": "src/ServerScriptService/Server"
				}
			},
			"StarterPlayer": {
				"$className": "StarterPlayer",
				"$ignoreUnknownInstances": true,
				"StarterPlayerScripts": {
					"$className": "StarterPlayerScripts",
					"$ignoreUnknownInstances": true,
					"Client": {
						"$path": "src/StarterPlayer/StarterPlayerScripts/Client"
					}
				}
			}
		}
	});
	fs::write(&proj, serde_json::to_string_pretty(&doc).unwrap()).unwrap();
	fs::write(dir.join("polaris.toml"), "scripts_only = true\n").unwrap();
	proj
}

fn make_script_addition(parent: Ref, name: &str, class: &str, source: &str) -> AddedSnapshot {
	let mut props = UstrMap::new();
	props.insert(ustr("Source"), Variant::String(source.to_owned()));
	let snap = Snapshot::new()
		.with_id(Ref::new())
		.with_name(name)
		.with_class(class)
		.with_properties(props);
	snap.as_new(parent)
}

fn find_ref_by_path(root: &Snapshot, segments: &[&str]) -> Option<Ref> {
	let mut current = root;
	for seg in segments {
		current = current.children.iter().find(|c| c.name == *seg)?;
	}
	Some(current.id)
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

#[test]
fn workspace_daemon_hot_reload_inherits_scripts_only_and_pulls_nested_paths_to_disk() {
	let root = unique_temp_dir("ws_pull_nested");
	let games_dir = root.join("games");
	let base_dir = games_dir.join("ExistingGame");
	let base_proj_path = write_base_game(&base_dir, "ExistingGame", 111111, 222222);

	let base_project = Project::load(&base_proj_path).unwrap();
	let base_core = Arc::new(Core::new_with_options(base_project, false, true, true).unwrap());
	base_core.consent().set_auto_accept(true);

	let port = free_port();
	let addr = format!("http://127.0.0.1:{port}");
	let ws_clone = games_dir.clone();
	thread::spawn(move || {
		let server = Server::new_workspace_with_defaults(
			vec![base_core],
			ws_clone,
			"127.0.0.1",
			port,
			None,
			true, // --scripts-only
			true,
			true, // -y
		);
		let _ = server.start();
	});
	wait_for_server(&addr);

	let client = Client::builder().timeout(Duration::from_secs(15)).build().unwrap();

	// Create CannonEgg with nested $path subfolders + polaris.toml (scripts_only = true)
	let cannon_dir = games_dir.join("CannonEgg");
	let cannon_proj = write_nested_path_game(&cannon_dir, "CannonEgg", 102366379366802, 10785731699);

	// Hot-register CannonEgg WITHOUT passing scriptsOnly in JSON body: must inherit
	// scripts_only = true from daemon `--scripts-only` and `polaris.toml`.
	let reg_resp = client
		.post(format!("{addr}/routes/register"))
		.json(&json!({ "project": cannon_proj.to_string_lossy() }))
		.send()
		.unwrap();
	assert!(
		reg_resp.status().is_success(),
		"register failed: {}",
		reg_resp.text().unwrap_or_default()
	);
	let reg_json: Value = reg_resp.json().unwrap();
	assert_eq!(reg_json["scriptsOnly"], Value::Bool(true));

	// Verify /status reports scriptsOnly == true and NO Windows `\\?\` prefix
	let status_before: Value = client
		.get(format!("{addr}/status"))
		.header("X-Polaris-Project", "CannonEgg")
		.send()
		.unwrap()
		.json()
		.unwrap();
	assert_eq!(status_before["scriptsOnly"], Value::Bool(true));
	assert_eq!(status_before["multiProject"], Value::Bool(true));
	assert_eq!(status_before["routeCount"], json!(2));
	assert!(!status_before["projectPath"]
		.as_str()
		.unwrap_or("")
		.starts_with(r"\\?\"));

	// Subscribe simulated Studio edit client (Team Create ON)
	let client_id: u32 = 777;
	let sub_resp = post_msgpack(
		&client,
		&format!("{addr}/subscribe"),
		&json!({
			"clientId": client_id,
			"name": "CannonEgg",
			"placeId": 102366379366802u64,
			"gameId": 10785731699u64,
			"role": "edit",
			"teamCreate": true,
		}),
	);
	assert!(
		sub_resp.status().is_success(),
		"subscribe failed: {}",
		sub_resp.text().unwrap_or_default()
	);

	let status_connected: Value = client
		.get(format!("{addr}/status"))
		.header("X-Polaris-Project", "CannonEgg")
		.send()
		.unwrap()
		.json()
		.unwrap();
	assert_eq!(status_connected["scriptsOnly"], Value::Bool(true));
	assert_eq!(status_connected["teamCreate"], Value::Bool(true));
	assert_eq!(status_connected["activeProject"], json!("CannonEgg"));
	assert!(!status_connected["activeProjectPath"]
		.as_str()
		.unwrap_or("")
		.starts_with(r"\\?\"));

	// Fetch root snapshot to get exact Ref IDs for nested $path folders & parent services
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
	assert!(
		snap_resp.status().is_success(),
		"snapshot failed ({}): {}",
		snap_resp.status(),
		snap_resp.text().unwrap_or_default()
	);
	let root_snap: Snapshot = rmp_serde::from_slice(&snap_resp.bytes().unwrap()).expect("decode root snapshot");

	let rs_ref = find_ref_by_path(&root_snap, &["ReplicatedStorage"]).expect("ReplicatedStorage ref");
	let modules_ref = find_ref_by_path(&root_snap, &["ReplicatedStorage", "Modules"]).expect("Modules ref");
	let shared_ref = find_ref_by_path(&root_snap, &["ReplicatedStorage", "Shared"]).expect("Shared ref");
	let sss_ref = find_ref_by_path(&root_snap, &["ServerScriptService"]).expect("ServerScriptService ref");
	let server_ref = find_ref_by_path(&root_snap, &["ServerScriptService", "Server"]).expect("Server ref");
	let client_ref = find_ref_by_path(&root_snap, &["StarterPlayer", "StarterPlayerScripts", "Client"])
		.expect("Client ref");

	// Spawn simulated Studio plugin thread handling PullRequest (>5 scripts to prove
	// changes_threshold bypass AND nested $path + direct-service writing)
	let plugin_addr = addr.clone();
	let plugin_handle = thread::spawn(move || {
		let pclient = Client::builder().timeout(Duration::from_secs(15)).build().unwrap();
		let read_resp = post_msgpack(
			&pclient,
			&format!("{plugin_addr}/read"),
			&json!({ "clientId": client_id }),
		);
		assert!(read_resp.status().is_success());
		let msg: Value = rmp_serde::from_slice(&read_resp.bytes().unwrap()).expect("decode read msg");
		let pull_req = &msg["PullRequest"];
		let req_id = pull_req["requestId"].as_str().expect("PullRequest requestId").to_owned();
		assert_eq!(pull_req["scriptsOnly"], Value::Bool(true));

		// Build 8 scripts across nested $path folders + direct service parents (> default threshold 5)
		let mut changes = Changes::new();
		changes.additions.push(make_script_addition(modules_ref, "MathUtil", "ModuleScript", "return { pi = 3.14 }\n"));
		changes.additions.push(make_script_addition(modules_ref, "EggStats", "ModuleScript", "return { max = 50 }\n"));
		changes.additions.push(make_script_addition(shared_ref, "Constants", "ModuleScript", "return { version = 1 }\n"));
		changes.additions.push(make_script_addition(server_ref, "Main", "Script", "print('server boot')\n"));
		changes.additions.push(make_script_addition(server_ref, "EggService", "ModuleScript", "return {}\n"));
		changes.additions.push(make_script_addition(client_ref, "HudController", "LocalScript", "print('hud')\n"));
		// Direct children under services that only had nested $path children
		changes.additions.push(make_script_addition(rs_ref, "DirectConfig", "ModuleScript", "return { direct = true }\n"));
		changes.additions.push(make_script_addition(sss_ref, "DirectBoot", "Script", "print('direct server')\n"));

		// Intentionally omit `force` (legacy plugin payload) to verify `/pull` active session forces write
		#[derive(serde::Serialize)]
		#[serde(rename_all = "camelCase")]
		struct LegacyWritePayload {
			client_id: u32,
			changes: Changes,
		}
		let write_resp = post_msgpack(
			&pclient,
			&format!("{plugin_addr}/write"),
			&LegacyWritePayload { client_id, changes },
		);
		assert!(
			write_resp.status().is_success(),
			"write failed: {}",
			write_resp.text().unwrap_or_default()
		);

		let rpc_resp = pclient
			.post(format!("{plugin_addr}/rpc/result"))
			.json(&json!({
				"clientId": client_id,
				"requestId": req_id,
				"ok": true,
				"dryRun": false,
				"additions": 8,
				"updates": 0,
				"removals": 0,
			}))
			.send()
			.unwrap();
		assert!(rpc_resp.status().is_success());
	});

	let pull_res: Value = client
		.post(format!("{addr}/pull"))
		.header("X-Polaris-Project", "CannonEgg")
		.json(&json!({
			"scriptsOnly": true,
			"dryRun": false,
			"timeoutMs": 10_000,
		}))
		.send()
		.unwrap()
		.json()
		.unwrap();

	plugin_handle.join().unwrap();

	assert_eq!(pull_res["ok"], Value::Bool(true), "pull failed: {pull_res}");
	assert_eq!(pull_res["additions"], json!(8));
	assert_eq!(pull_res["filesWritten"], json!(8));
	assert_eq!(pull_res["writtenPaths"].as_array().unwrap().len(), 8);

	// Verify real `.luau` files exist on disk with exact content
	assert_eq!(
		fs::read_to_string(cannon_dir.join("src/ReplicatedStorage/Modules/MathUtil.luau")).unwrap(),
		"return { pi = 3.14 }\n"
	);
	assert_eq!(
		fs::read_to_string(cannon_dir.join("src/ReplicatedStorage/Modules/EggStats.luau")).unwrap(),
		"return { max = 50 }\n"
	);
	assert_eq!(
		fs::read_to_string(cannon_dir.join("src/ReplicatedStorage/Shared/Constants.luau")).unwrap(),
		"return { version = 1 }\n"
	);
	assert_eq!(
		fs::read_to_string(cannon_dir.join("src/ServerScriptService/Server/Main.server.luau")).unwrap(),
		"print('server boot')\n"
	);
	assert_eq!(
		fs::read_to_string(cannon_dir.join("src/ServerScriptService/Server/EggService.luau")).unwrap(),
		"return {}\n"
	);
	assert_eq!(
		fs::read_to_string(cannon_dir.join("src/StarterPlayer/StarterPlayerScripts/Client/HudController.client.luau"))
			.unwrap(),
		"print('hud')\n"
	);
	assert_eq!(
		fs::read_to_string(cannon_dir.join("src/ReplicatedStorage/DirectConfig.luau")).unwrap(),
		"return { direct = true }\n"
	);
	assert_eq!(
		fs::read_to_string(cannon_dir.join("src/ServerScriptService/DirectBoot.server.luau")).unwrap(),
		"print('direct server')\n"
	);

	// Project map should now report all 8 scripts on disk
	let map_res: Value = client
		.get(format!("{addr}/project-map?scriptsOnly=true&compact=false"))
		.header("X-Polaris-Project", "CannonEgg")
		.send()
		.unwrap()
		.json()
		.unwrap();
	assert_eq!(map_res["total"], json!(8), "project map: {map_res}");

	let _ = fs::remove_dir_all(&root);
}

#[test]
fn pull_fails_loudly_when_studio_reports_additions_but_zero_files_written() {
	let root = unique_temp_dir("ws_pull_zero_files");
	let games_dir = root.join("games");
	let game_dir = games_dir.join("EmptyGame");
	let proj_path = write_nested_path_game(&game_dir, "EmptyGame", 555001, 555002);

	let project = Project::load(&proj_path).unwrap();
	let core = Arc::new(Core::new_with_options(project, false, true, true).unwrap());
	core.consent().set_auto_accept(true);

	let port = free_port();
	let addr = format!("http://127.0.0.1:{port}");
	let ws_clone = games_dir.clone();
	thread::spawn(move || {
		let server = Server::new_workspace_with_defaults(
			vec![core],
			ws_clone,
			"127.0.0.1",
			port,
			None,
			true,
			true,
			true,
		);
		let _ = server.start();
	});
	wait_for_server(&addr);

	let client = Client::builder().timeout(Duration::from_secs(10)).build().unwrap();
	let client_id: u32 = 888;
	let sub_resp = post_msgpack(
		&client,
		&format!("{addr}/subscribe"),
		&json!({
			"clientId": client_id,
			"name": "EmptyGame",
			"placeId": 555001u64,
			"gameId": 555002u64,
			"role": "edit",
		}),
	);
	assert!(sub_resp.status().is_success());

	// Simulate broken/no-op pull where Studio reports additions: 50 without writing anything
	let plugin_addr = addr.clone();
	let plugin_handle = thread::spawn(move || {
		let pclient = Client::builder().timeout(Duration::from_secs(10)).build().unwrap();
		let read_resp = post_msgpack(
			&pclient,
			&format!("{plugin_addr}/read"),
			&json!({ "clientId": client_id }),
		);
		let msg: Value = rmp_serde::from_slice(&read_resp.bytes().unwrap()).unwrap();
		let req_id = msg["PullRequest"]["requestId"].as_str().unwrap().to_owned();
		pclient
			.post(format!("{plugin_addr}/rpc/result"))
			.json(&json!({
				"clientId": client_id,
				"requestId": req_id,
				"ok": true,
				"dryRun": false,
				"additions": 50,
				"updates": 0,
				"removals": 0,
			}))
			.send()
			.unwrap();
	});

	let pull_res: Value = client
		.post(format!("{addr}/pull"))
		.json(&json!({
			"scriptsOnly": true,
			"dryRun": false,
			"timeoutMs": 10_000,
		}))
		.send()
		.unwrap()
		.json()
		.unwrap();

	plugin_handle.join().unwrap();

	assert_eq!(pull_res["ok"], Value::Bool(false), "expected loud failure: {pull_res}");
	assert_eq!(pull_res["errorCode"], json!("PULL_ZERO_FILES_WRITTEN"));
	assert_eq!(pull_res["filesWritten"], json!(0));
	assert_eq!(pull_res["writtenPaths"], json!([]));
	assert!(pull_res["error"].as_str().is_some_and(|e| e.contains("0 files")));

	let _ = fs::remove_dir_all(&root);
}

#[test]
fn diff_reports_studio_only_scripts_when_disk_is_empty() {
	let root = unique_temp_dir("ws_diff_empty_disk");
	let games_dir = root.join("games");
	let game_dir = games_dir.join("EmptyDiffGame");
	let proj_path = write_nested_path_game(&game_dir, "EmptyDiffGame", 666001, 666002);

	let project = Project::load(&proj_path).unwrap();
	let core = Arc::new(Core::new_with_options(project, false, true, true).unwrap());
	core.consent().set_auto_accept(true);

	let port = free_port();
	let addr = format!("http://127.0.0.1:{port}");
	let ws_clone = games_dir.clone();
	thread::spawn(move || {
		let server = Server::new_workspace_with_defaults(
			vec![core],
			ws_clone,
			"127.0.0.1",
			port,
			None,
			true,
			true,
			true,
		);
		let _ = server.start();
	});
	wait_for_server(&addr);

	let client = Client::builder().timeout(Duration::from_secs(10)).build().unwrap();
	let client_id: u32 = 889;
	assert!(post_msgpack(
		&client,
		&format!("{addr}/subscribe"),
		&json!({
			"clientId": client_id,
			"name": "EmptyDiffGame",
			"placeId": 666001u64,
			"gameId": 666002u64,
			"role": "edit",
		}),
	)
	.status()
	.is_success());

	// Simulate an older plugin that returns empty lists for DiffRequest (no studioDiffV2),
	// followed by answering the read-only ExecuteCode script inventory fallback.
	let plugin_addr = addr.clone();
	let plugin_handle = thread::spawn(move || {
		let pclient = Client::builder().timeout(Duration::from_secs(10)).build().unwrap();

		// 1. DiffRequest -> legacy empty response
		let read1 = post_msgpack(
			&pclient,
			&format!("{plugin_addr}/read"),
			&json!({ "clientId": client_id }),
		);
		let msg1: Value = rmp_serde::from_slice(&read1.bytes().unwrap()).unwrap();
		let diff_id = msg1["DiffRequest"]["requestId"].as_str().unwrap().to_owned();
		pclient
			.post(format!("{plugin_addr}/rpc/result"))
			.json(&json!({
				"clientId": client_id,
				"requestId": diff_id,
				"ok": true,
				"additions": [],
				"updates": [],
				"removals": [],
			}))
			.send()
			.unwrap();

		// 2. Fallback ExecuteCode -> return 3 Studio scripts
		let read2 = post_msgpack(
			&pclient,
			&format!("{plugin_addr}/read"),
			&json!({ "clientId": client_id }),
		);
		let msg2: Value = rmp_serde::from_slice(&read2.bytes().unwrap()).unwrap();
		let exec_id = msg2["ExecuteCode"]["requestId"].as_str().unwrap().to_owned();
		pclient
			.post(format!("{plugin_addr}/exec/result"))
			.json(&json!({
				"clientId": client_id,
				"requestId": exec_id,
				"ok": true,
				"mode": "edit",
				"durationMs": 5,
				"logs": [],
				"result": [
					{
						"kind": "remove",
						"name": "Main",
						"className": "Script",
						"path": "ServerScriptService.Server.Main",
						"properties": []
					},
					{
						"kind": "remove",
						"name": "MathUtil",
						"className": "ModuleScript",
						"path": "ReplicatedStorage.Modules.MathUtil",
						"properties": []
					},
					{
						"kind": "remove",
						"name": "HudController",
						"className": "LocalScript",
						"path": "StarterPlayer.StarterPlayerScripts.Client.HudController",
						"properties": []
					}
				]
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
	let removals = diff_res["removals"].as_array().expect("removals array");
	assert_eq!(removals.len(), 3, "expected 3 Studio-only scripts in diff: {diff_res}");

	let _ = fs::remove_dir_all(&root);
}

#[test]
fn bootstrap_end_to_end_writes_luau_files_and_hot_registers_with_scripts_only() {
	let root = unique_temp_dir("ws_bootstrap_e2e");
	let games_dir = root.join("games");
	let existing_dir = games_dir.join("ExistingGame");
	let existing_proj = write_base_game(&existing_dir, "ExistingGame", 333001, 333002);

	let existing_project = Project::load(&existing_proj).unwrap();
	let existing_core = Arc::new(Core::new_with_options(existing_project, false, true, true).unwrap());
	existing_core.consent().set_auto_accept(true);

	let port = free_port();
	let addr = format!("http://127.0.0.1:{port}");
	let ws_clone = games_dir.clone();
	thread::spawn(move || {
		let server = Server::new_workspace_with_defaults(
			vec![existing_core],
			ws_clone,
			"127.0.0.1",
			port,
			None,
			true, // --scripts-only
			true,
			true, // -y
		);
		let _ = server.start();
	});
	wait_for_server(&addr);

	let client = Client::builder().timeout(Duration::from_secs(10)).build().unwrap();
	let client_id: u32 = 901;
	assert!(post_msgpack(
		&client,
		&format!("{addr}/subscribe"),
		&json!({
			"clientId": client_id,
			"name": "ExistingGame",
			"placeId": 333001u64,
			"gameId": 333002u64,
			"role": "edit",
		}),
	)
	.status()
	.is_success());

	// Simulate Studio handling bootstrap ExecuteCode: parse TOKEN, upload blob, reply exec/result
	let plugin_addr = addr.clone();
	let plugin_handle = thread::spawn(move || {
		let pclient = Client::builder().timeout(Duration::from_secs(10)).build().unwrap();
		let read_resp = post_msgpack(
			&pclient,
			&format!("{plugin_addr}/read"),
			&json!({ "clientId": client_id }),
		);
		let msg: Value = rmp_serde::from_slice(&read_resp.bytes().unwrap()).unwrap();
		let exec_req = &msg["ExecuteCode"];
		let exec_id = exec_req["requestId"].as_str().unwrap().to_owned();
		let code = exec_req["code"].as_str().unwrap();
		let token_line = code
			.lines()
			.find(|l| l.starts_with("local TOKEN = "))
			.expect("TOKEN line");
		let token = token_line
			.trim_start_matches("local TOKEN = ")
			.trim()
			.trim_matches('"')
			.to_owned();

		let payload = serde_json::to_vec(&json!({
			"placeId": 102366379366802u64,
			"gameId": 10785731699u64,
			"placeName": "CannonEgg",
			"scripts": [
				{
					"service": "ReplicatedStorage",
					"segments": ["Modules", "EggConfig"],
					"className": "ModuleScript",
					"source": "return { eggs = 50 }\n",
					"hasChildScripts": false
				},
				{
					"service": "ServerScriptService",
					"segments": ["Server", "Main"],
					"className": "Script",
					"source": "print('cannon server')\n",
					"hasChildScripts": false
				},
				{
					"service": "StarterPlayer",
					"segments": ["StarterPlayerScripts", "Client", "Hud"],
					"className": "LocalScript",
					"source": "print('cannon client')\n",
					"hasChildScripts": false
				}
			]
		}))
		.unwrap();

		let blob_resp = pclient
			.post(format!("{plugin_addr}/snapshot-blob/{token}"))
			.header("Content-Type", "application/octet-stream")
			.body(payload.clone())
			.send()
			.unwrap();
		assert!(blob_resp.status().is_success());

		pclient
			.post(format!("{plugin_addr}/exec/result"))
			.json(&json!({
				"clientId": client_id,
				"requestId": exec_id,
				"ok": true,
				"mode": "edit",
				"durationMs": 12,
				"logs": [],
				"result": {
					"ok": true,
					"token": token,
					"scriptCount": 3,
					"payloadBytes": payload.len(),
				}
			}))
			.send()
			.unwrap();
	});

	let boot_dir = games_dir.join("CannonEgg");
	let output = std::process::Command::new(env!("CARGO_BIN_EXE_polaris"))
		.args([
			"bootstrap",
			boot_dir.to_str().unwrap(),
			"--from-studio",
			"--name",
			"CannonEgg",
			"--host",
			"127.0.0.1",
			"--port",
			&port.to_string(),
			"--timeout",
			"10",
			"--json",
		])
		.output()
		.expect("run polaris bootstrap");
	assert!(
		output.status.success(),
		"polaris bootstrap failed: stdout={} stderr={}",
		String::from_utf8_lossy(&output.stdout),
		String::from_utf8_lossy(&output.stderr)
	);
	let boot_res: Value = serde_json::from_slice(&output.stdout).expect("parse bootstrap json");

	plugin_handle.join().unwrap();

	assert_eq!(boot_res["ok"], Value::Bool(true), "bootstrap failed: {boot_res}");
	assert_eq!(boot_res["filesWritten"], json!(3));
	assert_eq!(boot_res["writtenPaths"].as_array().unwrap().len(), 3);
	assert_eq!(boot_res["daemonRegistered"], Value::Bool(true));
	assert_eq!(boot_res["scriptsOnly"], Value::Bool(true));

	// Verify real .luau files exist on disk
	assert!(boot_dir.join("src/ReplicatedStorage/Modules/EggConfig.luau").is_file());
	assert!(boot_dir.join("src/ServerScriptService/Server/Main.server.luau").is_file());
	assert!(boot_dir
		.join("src/StarterPlayer/StarterPlayerScripts/Client/Hud.client.luau")
		.is_file());

	// Verify hot-registered route on daemon has scriptsOnly == true and clean path (no `\\?\`)
	let status_res: Value = client
		.get(format!("{addr}/status"))
		.header("X-Polaris-Project", "CannonEgg")
		.send()
		.unwrap()
		.json()
		.unwrap();
	assert_eq!(status_res["scriptsOnly"], Value::Bool(true));
	assert!(!status_res["projectPath"]
		.as_str()
		.unwrap_or("")
		.starts_with(r"\\?\"));

	// Verify generated default.project.json loads into Core cleanly (no $className+$path error)
	let loaded = Project::load(&boot_dir.join("default.project.json")).unwrap();
	let loaded_core = Core::new_with_options(loaded, false, true, true).unwrap();
	let map = loaded_core.collect_project_map(true, None, 100, false);
	assert_eq!(map["total"], json!(3));

	let _ = fs::remove_dir_all(&root);
}
