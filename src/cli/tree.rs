use anyhow::Result;
use clap::Parser;
use serde::Serialize;
use serde_json::Value;
use std::path::PathBuf;

use crate::{
	argon_error,
	cli::{client_util, Cli},
};

/// Inspect the live Roblox Studio DataModel hierarchy (with optional spatial bounds, SpawnLocations, ProximityPrompts, and Lighting)
#[derive(Parser)]
pub struct Tree {
	/// Root DataModel path (e.g. game, game.Workspace, game.Workspace.Map, @selection)
	#[arg(default_value = "game")]
	path: String,

	/// Maximum traversal depth (0..6)
	#[arg(short = 'd', long, default_value_t = 2)]
	depth: usize,

	/// Include spatial pos/size per Part/Model plus SpawnLocations, ProximityPrompts, and Lighting summary
	#[arg(long)]
	bounds: bool,

	/// Only include scripts (LuaSourceContainer)
	#[arg(long)]
	scripts_only: bool,

	/// Filter by one or more Roblox ClassNames
	#[arg(short = 'c', long = "class")]
	class_filter: Vec<String>,

	/// Maximum number of tree nodes to return (1..250)
	#[arg(long, default_value_t = 60)]
	max_nodes: usize,

	/// Maximum direct children expanded per parent node (4..100)
	#[arg(long, default_value_t = 24)]
	max_children: usize,

	/// Target DataModel mode: edit, server, or client
	#[arg(short = 'm', long, default_value = "edit")]
	mode: String,

	/// Project path (for multi-project routing)
	#[arg(long)]
	project: Option<PathBuf>,

	/// Timeout in seconds waiting for Studio
	#[arg(short = 't', long, default_value_t = 15)]
	timeout: u64,

	/// Session identifier
	#[arg(short = 's', long)]
	session: Option<String>,

	/// Server host name
	#[arg(short = 'H', long)]
	host: Option<String>,

	/// Server port
	#[arg(short = 'P', long)]
	port: Option<u16>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TreePayload {
	path: String,
	depth: usize,
	#[serde(skip_serializing_if = "Option::is_none")]
	class_filter: Option<Vec<String>>,
	max_nodes: usize,
	max_children: usize,
	scripts_only: bool,
	bounds: bool,
	mode: String,
	timeout_ms: u64,
}

impl Tree {
	pub fn main(self) -> Result<()> {
		let project_path = client_util::resolve_optional_project(self.project);
		let target = client_util::resolve_target(project_path.as_deref(), self.session, self.host, self.port)?;
		let timeout_ms = self.timeout.saturating_mul(1000).clamp(1000, 60_000);
		let class_filter = if self.class_filter.is_empty() {
			None
		} else {
			Some(self.class_filter)
		};

		let payload = TreePayload {
			path: self.path,
			depth: self.depth.clamp(0, 6),
			class_filter,
			max_nodes: self.max_nodes.clamp(1, 250),
			max_children: self.max_children.clamp(4, 100),
			scripts_only: self.scripts_only,
			bounds: self.bounds,
			mode: self.mode,
			timeout_ms,
		};

		let client = client_util::shared_client();
		let resp = client_util::with_headers_timeout(
			client.post(format!("{}/tree", target.address)).json(&payload),
			&target,
			timeout_ms + 5000,
		)
		.send()?;
		let text = resp.text()?;
		let value: Value = serde_json::from_str(&text).unwrap_or_else(|_| {
			serde_json::json!({
				"ok": false,
				"error": text,
			})
		});
		let ok = value.get("ok").and_then(Value::as_bool).unwrap_or(false);

		if Cli::json() {
			println!("{}", serde_json::to_string(&value)?);
			if !ok {
				std::process::exit(1);
			}
			return Ok(());
		}

		if ok {
			let compact = crate::cli::mcp::compact_tree_response(value);
			if let Some(text) = compact.as_str() {
				println!("{text}");
			} else {
				println!("{}", serde_json::to_string(&compact)?);
			}
		} else {
			argon_error!("tree failed: {}", value["error"].as_str().unwrap_or("unknown error"));
			std::process::exit(1);
		}

		Ok(())
	}
}
