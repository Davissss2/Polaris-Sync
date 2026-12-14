//! Integration tests covering the 10 reliability improvements:
//! 1. Offline Luau syntax pre-validator (including zero false positives on the entire Polaris plugin)
//! 2. SHA-256 source hashing and line-ending normalization
//! 3. Safe sync defaults (`keep_unknowns == true`, `--scripts-only` filtering)
//! 4. Structured RPC broker for exec / diff / pull / sync-file
//! 5. Asset & permission auditing (`audit_tree` + Studio audit snippet)
//! 6. Multi-project Router placeId/gameId routing
//! 7. Queue role routing (`edit`, `server`, `client`) and Playtest survival

use polaris::{
	audit::{audit_tree, build_studio_audit_luau, merge_studio_checks, StudioAssetCheck},
	core::{
		changes::Changes,
		filter_changes_scripts_only,
		hash::{sha256_hex, sha256_source},
		meta::Meta,
		queue::Queue,
		rpc::RpcBroker,
		snapshot::Snapshot,
		tree::Tree,
	},
	luau_check::{validate_luau, validate_luau_file},
	server::ExecuteCode,
};
use rbx_dom_weak::{types::Variant, ustr, HashMapExt, UstrMap};
use serde_json::json;
use std::{fs, path::Path, time::Duration};

fn collect_luau_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
	let Ok(entries) = fs::read_dir(dir) else {
		return;
	};
	for entry in entries.flatten() {
		let path = entry.path();
		if path.is_dir() {
			collect_luau_files(&path, out);
		} else if path.extension().and_then(|e| e.to_str()) == Some("luau") {
			out.push(path);
		}
	}
}

#[test]
fn luau_validator_accepts_entire_polaris_plugin_without_false_positives() {
	let plugin_src = Path::new(env!("CARGO_MANIFEST_DIR")).join("plugin/src");
	let mut files = Vec::new();
	collect_luau_files(&plugin_src, &mut files);
	assert!(
		files.len() >= 20,
		"expected at least 20 Luau files in plugin/src, found {}",
		files.len()
	);

	let mut failures = Vec::new();
	for file in files {
		let issues = validate_luau_file(&file);
		if !issues.is_empty() {
			failures.push((file, issues));
		}
	}

	assert!(
		failures.is_empty(),
		"Luau validator reported false positives on plugin/src: {failures:#?}"
	);
}

#[test]
fn luau_validator_blocks_broken_scripts_before_push() {
	let broken_ops = "if a != b && c || d then print(1) end";
	let issues = validate_luau(broken_ops, Some("Bad.luau"));
	assert!(issues.len() >= 3);

	let unclosed = "local function f()\n\tif true then\n\t\tprint('hi')\nend\n";
	let issues = validate_luau(unclosed, Some("Unclosed.luau"));
	assert!(!issues.is_empty());

	let bad_string = "local s = \"unterminated\nreturn s";
	let issues = validate_luau(bad_string, Some("Str.luau"));
	assert!(!issues.is_empty());
}

#[test]
fn meta_defaults_to_keeping_unknown_instances() {
	assert!(Meta::new().keep_unknowns);
	assert!(Meta::default().keep_unknowns);
}

#[test]
fn scripts_only_filter_protects_ui_pbr_and_audio() {
	let mut tree = Tree::new(Snapshot::new().with_name("DataModel"));
	let root = tree.root_ref();

	let script_snap = Snapshot::new().with_name("Main").with_class("Script");
	let gui_snap = Snapshot::new().with_name("HUD").with_class("ScreenGui");
	let sound_snap = Snapshot::new().with_name("BGM").with_class("Sound");

	let script_id = tree.insert_instance(script_snap.clone(), root);
	let gui_id = tree.insert_instance(gui_snap.clone(), root);
	let sound_id = tree.insert_instance(sound_snap.clone(), root);

	let mut changes = Changes::new();
	changes.add(script_snap, root);
	changes.add(gui_snap, root);
	changes.add(sound_snap, root);
	changes.remove(script_id);
	changes.remove(gui_id);
	changes.remove(sound_id);

	let filtered = filter_changes_scripts_only(changes, &tree);
	assert_eq!(filtered.additions.len(), 1);
	assert_eq!(filtered.additions[0].class.as_str(), "Script");
	assert_eq!(filtered.removals.len(), 1);
	assert_eq!(filtered.removals[0], script_id);
}

#[test]
fn queue_routes_exec_by_role_edit_server_client() {
	let queue = Queue::new();
	queue.subscribe_with_role(1, "EditDM", "edit").unwrap();
	queue.subscribe_with_role(2, "ServerPlaytest", "server").unwrap();
	queue.subscribe_with_role(3, "ClientPlaytest", "client").unwrap();

	assert!(queue.has_client_with_role("edit"));
	assert!(queue.has_client_with_role("server"));
	assert!(queue.has_client_with_role("client"));

	let delivered = queue
		.push_to_role(
			ExecuteCode {
				code: String::from("return 1"),
				request_id: Some(String::from("req-1")),
				mode: Some(String::from("server")),
				rollback: false,
				timeout_ms: None,
			},
			"server",
		)
		.unwrap();
	assert!(delivered);

	// Server listener got the message
	let msg = queue.get(2).unwrap();
	assert!(msg.is_some());
}

#[test]
fn sha256_checksum_detects_drift_and_normalizes_crlf() {
	let a = sha256_source("local x = 1\r\nreturn x\r\n");
	let b = sha256_source("local x = 1\nreturn x\n");
	let c = sha256_source("local x = 2\nreturn x\n");
	assert_eq!(a, b);
	assert_ne!(a, c);
	assert_eq!(sha256_hex(b"").len(), 64);
}

#[test]
fn rpc_broker_handles_exec_response_and_timeout() {
	let broker = RpcBroker::new();
	let (id, rx) = broker.register();
	assert!(broker.complete(
		&id,
		json!({
			"requestId": id,
			"ok": true,
			"result": "hello",
			"logs": [{ "level": "print", "message": "hi" }],
			"mode": "edit",
			"durationMs": 5
		})
	));
	let res = broker.wait_json(&id, rx, Duration::from_secs(1)).unwrap();
	assert_eq!(res["ok"], true);
	assert_eq!(res["result"], "hello");

	let (id2, rx2) = broker.register();
	assert!(broker.wait_json(&id2, rx2, Duration::from_millis(20)).is_err());
}

#[test]
fn asset_audit_detects_broken_temp_legacy_and_merges_studio_checks() {
	let mut tree = Tree::new(Snapshot::new().with_name("DataModel"));
	let root = tree.root_ref();

	let mut sound_props = UstrMap::new();
	sound_props.insert(ustr("SoundId"), Variant::String(String::from("rbxassetid://0")));
	tree.insert_instance(
		Snapshot::new()
			.with_name("BrokenSound")
			.with_class("Sound")
			.with_properties(sound_props),
		root,
	);

	let mut script_props = UstrMap::new();
	script_props.insert(
		ustr("Source"),
		Variant::String(String::from(
			"local a = \"rbxtemp://42\"\nlocal b = \"rbxassetid://987654321\"\n",
		)),
	);
	tree.insert_instance(
		Snapshot::new()
			.with_name("Loader")
			.with_class("ModuleScript")
			.with_properties(script_props),
		root,
	);

	let mut report = audit_tree(&tree);
	assert!(!report.ok);
	assert!(report.issues.iter().any(|i| i.kind == "zero_id"));
	assert!(report.issues.iter().any(|i| i.kind == "temp_asset"));
	assert_eq!(report.unique_asset_ids, vec![987654321]);

	let luau = build_studio_audit_luau(&report.unique_asset_ids, &[987654321], true);
	assert!(luau.contains("987654321"));
	assert!(luau.contains("TimeLength"));
	assert!(luau.contains("GetObjects"));
	assert!(validate_luau(&luau, Some("audit.luau")).is_empty());

	merge_studio_checks(
		&mut report,
		vec![StudioAssetCheck {
			asset_id: 987654321,
			ok: false,
			name: Some(String::from("BrokenAudio")),
			asset_type_id: Some(3),
			preload_status: Some(String::from("Failure")),
			resolved_image_id: Some(String::from("rbxassetid://555555")),
			sound_loaded: Some(false),
			time_length: Some(0.0),
			sound_mute_or_denied: Some(true),
			error: Some(String::from("Sound failed to load or TimeLength <= 0.05s")),
		}],
	);
	assert!(report.issues.iter().any(|i| i.kind == "sound_unplayable"));
	assert!(report.issues.iter().any(|i| i.kind == "decal_instead_of_image"));
	assert_eq!(report.resolved_images.len(), 1);
	assert_eq!(report.resolved_images[0].image_id, 555555);
}

#[test]
fn queue_defers_disk_changes_during_playtest_and_flushes_on_return_to_edit() {
	let queue = Queue::new();
	queue.subscribe_with_role(1, "EditDM", "edit").unwrap();
	assert!(!queue.is_in_playtest());

	// Playtest starts: server bridge subscribes
	queue.subscribe_with_role(2, "ServerPlaytest", "server").unwrap();
	assert!(queue.is_in_playtest());

	// Disk edit arrives during Playtest -> must be deferred, not sent to paused Edit DM
	let mut changes = Changes::new();
	changes.add(
		Snapshot::new().with_name("Combat").with_class("ModuleScript"),
		rbx_dom_weak::types::Ref::new(),
	);
	queue.push(polaris::server::SyncChanges(changes), None).unwrap();

	assert_eq!(queue.pending_playtest_changes(), 1);

	// Playtest ends -> server bridge unsubscribes -> deferred changes flush to Edit DM
	queue.unsubscribe(2).unwrap();
	assert!(!queue.is_in_playtest());
	assert_eq!(queue.pending_playtest_changes(), 0);

	let delivered = queue.get(1).unwrap();
	assert!(matches!(delivered, Some(polaris::server::Message::SyncChanges(_))));
}

#[test]
fn kill_serve_process_never_kills_current_or_mcp_process() {
	let self_pid = std::process::id();
	assert!(polaris::util::is_mcp_process(self_pid));
	assert!(!polaris::util::kill_serve_process(self_pid));
}

#[test]
fn compile_check_and_verify_sync_messages_serialize_with_expected_keys() {
	let compile_msg = polaris::server::Message::CompileCheckRequest(polaris::server::CompileCheckRequest {
		request_id: String::from("req-compile"),
		scripts: vec![polaris::server::CompileCheckScript {
			file: String::from("src/UIController.luau"),
			source: String::from("local x = 1\nreturn x"),
		}],
	});
	let compile_json = serde_json::to_value(&compile_msg).unwrap();
	assert_eq!(compile_json["CompileCheckRequest"]["requestId"], "req-compile");
	assert_eq!(
		compile_json["CompileCheckRequest"]["scripts"][0]["file"],
		"src/UIController.luau"
	);

	let verify_msg = polaris::server::Message::VerifySyncRequest(polaris::server::VerifySyncRequest {
		request_id: String::from("req-verify"),
		scripts: vec![polaris::server::VerifySyncEntry {
			id: rbx_dom_weak::types::Ref::new(),
			file: String::from("src/Main.server.luau"),
			path: String::from("ServerScriptService.Main"),
			disk_hash: sha256_source("print('ok')"),
		}],
		validate: true,
	});
	let verify_json = serde_json::to_value(&verify_msg).unwrap();
	assert_eq!(verify_json["VerifySyncRequest"]["requestId"], "req-verify");
	assert_eq!(verify_json["VerifySyncRequest"]["validate"], true);
	assert_eq!(
		verify_json["VerifySyncRequest"]["scripts"][0]["diskHash"],
		sha256_source("print('ok')")
	);
}

#[test]
fn cli_parses_serve_stop_and_push_mode() {
	use clap::Parser;
	use polaris::cli::Cli;

	assert!(Cli::try_parse_from(["polaris", "serve"]).is_ok());
	assert!(Cli::try_parse_from(["polaris", "serve", "."]).is_ok());
	assert!(Cli::try_parse_from(["polaris", "serve", "default.project.json", "--port", "8003"]).is_ok());
	assert!(Cli::try_parse_from(["polaris", "serve", "stop"]).is_ok());
	assert!(Cli::try_parse_from(["polaris", "serve", "stop", "--port", "8003"]).is_ok());
	assert!(Cli::try_parse_from(["polaris", "serve", "stop", "--all"]).is_ok());
	assert!(Cli::try_parse_from(["polaris", "push", "--mode", "edit"]).is_ok());
	assert!(Cli::try_parse_from(["polaris", "push", "--mode", "server"]).is_ok());
	assert!(Cli::try_parse_from(["polaris", "switch-port", "8003"]).is_ok());
	assert!(Cli::try_parse_from(["polaris", "set-port", "8003", "--host", "localhost", "--wait", "2"]).is_ok());
	assert!(Cli::try_parse_from(["polaris", "serve", "--port", "8003", "--no-switch-plugin"]).is_ok());
}

#[test]
fn switch_server_message_and_queue_delivery() {
	let queue = Queue::new();
	queue.subscribe_with_role(10, "EditStudio", "edit").unwrap();
	queue.subscribe_with_role(11, "PlayServer", "server").unwrap();

	let msg = polaris::server::SwitchServer {
		host: polaris::plugin_target::normalize_host("127.0.0.1"),
		port: 8003,
		nonce: 42,
		place_ids: vec![12345],
		game_id: Some(999),
		place_name: Some(String::from("Overgrown")),
		from_port: Some(8000),
		force: false,
	};

	let encoded = serde_json::to_value(polaris::server::Message::SwitchServer(msg.clone())).unwrap();
	assert_eq!(encoded["SwitchServer"]["host"], "localhost");
	assert_eq!(encoded["SwitchServer"]["port"], 8003);
	assert_eq!(encoded["SwitchServer"]["nonce"], 42);
	assert_eq!(encoded["SwitchServer"]["placeIds"][0], 12345);
	assert_eq!(encoded["SwitchServer"]["gameId"], 999);
	assert_eq!(encoded["SwitchServer"]["placeName"], "Overgrown");
	assert_eq!(encoded["SwitchServer"]["fromPort"], 8000);
	assert_eq!(encoded["SwitchServer"]["force"], false);

	let count = queue.push_to_role_count(msg, "edit").unwrap();
	assert_eq!(count, 1);

	let received = queue.get(10).unwrap();
	assert!(matches!(received, Some(polaris::server::Message::SwitchServer(_))));

	// Playtest server bridge should not receive Edit SwitchServer
	let exec_msg = ExecuteCode {
		code: String::from("return 1"),
		request_id: Some(String::from("r-srv")),
		mode: Some(String::from("server")),
		rollback: false,
		timeout_ms: None,
	};
	assert!(queue.push_to_role(exec_msg, "server").unwrap());
	let srv_received = queue.get(11).unwrap();
	assert!(matches!(srv_received, Some(polaris::server::Message::ExecuteCode(_))));

	assert_eq!(polaris::plugin_target::normalize_host("0.0.0.0"), "localhost");
	assert_eq!(polaris::plugin_target::normalize_host("::1"), "localhost");
	assert_eq!(polaris::plugin_target::normalize_host("192.168.1.50"), "192.168.1.50");
}

#[test]
fn multi_studio_isolation_editor_lock_and_target_routing() {
	use polaris::plugin_target::{select_best_target, PluginTarget};

	// 1. Queue single-editor lock allows Playtest bridges but detects a 2nd Edit Studio
	let queue = Queue::new();
	queue.subscribe_with_role(101, "GameA", "edit").unwrap();
	queue.subscribe_with_role(102, "GameA_Server", "server").unwrap();
	assert!(queue.has_other_edit_client(101).is_none());
	assert_eq!(queue.has_other_edit_client(202), Some((101, String::from("GameA"))));

	// 2. Concurrent directives for multiple Studio windows resolve strictly per window
	let targets = vec![
		PluginTarget {
			host: String::from("localhost"),
			port: 8001,
			nonce: 100,
			place_ids: vec![111],
			game_id: None,
			place_name: None,
			from_port: None,
			force: false,
		},
		PluginTarget {
			host: String::from("localhost"),
			port: 8002,
			nonce: 101,
			place_ids: vec![222],
			game_id: None,
			place_name: None,
			from_port: None,
			force: false,
		},
		PluginTarget {
			host: String::from("localhost"),
			port: 8003,
			nonce: 102,
			place_ids: vec![],
			game_id: None,
			place_name: Some(String::from("SandboxLocal")),
			from_port: None,
			force: false,
		},
	];

	// Studio 1 (PlaceId 111) gets :8001
	assert_eq!(
		select_best_target(&targets, Some(111), Some(1), Some("GameA")).map(|t| t.port),
		Some(8001)
	);
	// Studio 2 (PlaceId 222) gets :8002
	assert_eq!(
		select_best_target(&targets, Some(222), Some(2), Some("GameB")).map(|t| t.port),
		Some(8002)
	);
	// Studio 3 (local .rbxl PlaceId=0 named SandboxLocal.rbxl) gets :8003, NEVER hijacked by 111/222
	assert_eq!(
		select_best_target(&targets, Some(0), Some(0), Some("SandboxLocal.rbxl")).map(|t| t.port),
		Some(8003)
	);
	// Unrelated local .rbxl (PlaceId=0 named OtherLocal.rbxl) matches NONE
	assert_eq!(
		select_best_target(&targets, Some(0), Some(0), Some("OtherLocal.rbxl")),
		None
	);
}
