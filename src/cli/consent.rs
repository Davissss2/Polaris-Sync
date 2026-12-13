use anyhow::{bail, Context, Result};
use clap::Parser;
use reqwest::header::CONTENT_TYPE;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;

use crate::{
	argon_info,
	cli::{client_util, Cli},
	core::consent::Pending,
};

/// Report or answer the confirmation a session is waiting on
#[derive(Parser)]
pub struct Consent {
	/// Accept the pending prompt
	#[arg(long, conflicts_with = "reject")]
	accept: bool,

	/// Reject the pending prompt
	#[arg(long)]
	reject: bool,

	/// Session identifier
	#[arg()]
	session: Option<String>,

	/// Project path (for multi-project routing)
	#[arg(long)]
	project: Option<PathBuf>,

	/// Server host name
	#[arg(short = 'H', long)]
	host: Option<String>,

	/// Server port
	#[arg(short = 'P', long)]
	port: Option<u16>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StatusReply {
	/// Older servers do not send this field at all
	#[serde(default)]
	pending: Option<Pending>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DecideRequest {
	client_id: u32,
	accept: bool,
}

impl Consent {
	pub fn main(self) -> Result<()> {
		let project_path = client_util::resolve_optional_project(self.project);
		let target = client_util::resolve_target(project_path.as_deref(), self.session, self.host, self.port)?;

		let decision = if self.accept {
			Some("accept")
		} else if self.reject {
			Some("reject")
		} else {
			None
		};

		let result = run_consent(&target, decision)?;

		if Cli::json() {
			println!("{}", serde_json::to_string_pretty(&result)?);
			return Ok(());
		}

		if let Some(dec) = decision {
			argon_info!(
				"{} the {} confirmation for client {}",
				if dec == "accept" { "Accepted" } else { "Rejected" },
				result["kind"].as_str().unwrap_or("-"),
				result["clientId"].as_u64().unwrap_or(0)
			);
		} else if result.is_null() {
			argon_info!("There is no pending confirmation for this session");
		} else {
			argon_info!(
				"Waiting on a {} confirmation for client {}:\n\n{}\n\nAnswer it with `polaris consent --accept` or `--reject`",
				result["kind"].as_str().unwrap_or("-"),
				result["clientId"].as_u64().unwrap_or(0),
				result["message"].as_str().unwrap_or("")
			);
		}

		Ok(())
	}
}

pub fn run_consent(target: &client_util::TargetSession, decision: Option<&str>) -> Result<Value> {
	let pending = fetch_pending(target)?;

	let Some(decision) = decision else {
		return Ok(serde_json::to_value(pending)?);
	};

	let accept = match decision {
		"accept" => true,
		"reject" => false,
		other => bail!("Invalid consent decision '{other}'. Expected 'accept' or 'reject'"),
	};

	let pending = pending.context("There is no pending confirmation to answer")?;
	decide(target, pending.client_id, accept)?;

	Ok(serde_json::json!({
		"clientId": pending.client_id,
		"kind": pending.kind,
		"message": pending.message,
		"accepted": accept,
	}))
}

fn fetch_pending(target: &client_util::TargetSession) -> Result<Option<Pending>> {
	let client = client_util::shared_client();
	let response =
		client_util::with_headers_timeout(client.get(format!("{}/status", target.address)), target, 1500).send()?;

	if !response.status().is_success() {
		bail!("The session did not answer: {}", response.status());
	}

	Ok(response.json::<StatusReply>()?.pending)
}

fn decide(target: &client_util::TargetSession, client_id: u32, accept: bool) -> Result<()> {
	let body = rmp_serde::to_vec(&DecideRequest { client_id, accept })?;

	let client = client_util::shared_client();
	let response = client_util::with_headers_timeout(
		client
			.post(format!("{}/consent/decide", target.address))
			.header(CONTENT_TYPE, "application/msgpack")
			.body(body),
		target,
		5000,
	)
	.send()?;

	if !response.status().is_success() {
		let status = response.status();
		let body = response.text().unwrap_or_default();

		bail!("The session refused the answer: {status} {body}");
	}

	Ok(())
}
