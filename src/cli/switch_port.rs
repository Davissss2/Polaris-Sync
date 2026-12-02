use anyhow::Result;
use clap::Parser;
use colored::Colorize;

use crate::{argon_info, argon_warn, cli::Cli, plugin_target};

/// Remotely switch which host and port the Roblox Studio plugin connects to
#[derive(Parser)]
#[command(visible_alias = "set-port", alias = "plugin-port")]
pub struct SwitchPort {
	/// Target Polaris server port (1-65535)
	#[arg()]
	port: u16,

	/// Target Polaris server host
	#[arg(short = 'H', long, default_value = "localhost")]
	host: String,

	/// Only switch Studio windows currently open on this PlaceId
	#[arg(long)]
	place_id: Option<u64>,

	/// Only switch Studio windows currently open on this GameId (UniverseId)
	#[arg(long)]
	game_id: Option<u64>,

	/// Only switch Studio windows whose place/file name matches (ideal for local .rbxl files)
	#[arg(long)]
	place_name: Option<String>,

	/// Only switch a Studio window currently connected to this Polaris port
	#[arg(long)]
	from_port: Option<u16>,

	/// Force switch even on Studio windows already connected to another project
	#[arg(short = 'f', long)]
	force: bool,

	/// Seconds to wait for Studio to switch and connect (0 = fire-and-forget)
	#[arg(short = 'w', long, default_value_t = 4)]
	wait: u64,
}

impl SwitchPort {
	pub fn main(self) -> Result<()> {
		let place_ids = self.place_id.into_iter().collect();
		let wait_ms = self.wait.saturating_mul(1000);
		let report = plugin_target::redirect_studio_plugin_scoped(
			&self.host,
			self.port,
			place_ids,
			self.game_id,
			self.place_name,
			self.from_port,
			self.force,
			wait_ms,
		)?;

		if Cli::json() {
			println!("{}", serde_json::to_string_pretty(&report)?);
			return Ok(());
		}

		if report.already_connected {
			argon_info!(
				"Roblox Studio is already connected to {}",
				report.address.bold()
			);
		} else if report.studio_connected {
			argon_info!(
				"Switched Roblox Studio plugin to {} (connected)",
				report.address.bold()
			);
		} else if report.clients_notified > 0 || report.beacon_served {
			argon_info!(
				"Sent switch directive for {} to Roblox Studio ({} client(s) notified)",
				report.address.bold(),
				report.clients_notified
			);
		} else {
			argon_warn!(
				"Saved plugin target {} (Studio will switch automatically on next scan)",
				report.address.bold()
			);
		}

		Ok(())
	}
}
