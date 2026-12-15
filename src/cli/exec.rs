use anyhow::{bail, Result};
use clap::{Parser, ValueEnum};
use reqwest::header::CONTENT_TYPE;
use serde::Serialize;
use std::{fs, path::Path, path::PathBuf};

use crate::{
	argon_error, argon_info, argon_warn,
	cli::{client_util, Cli},
	core::rpc::ExecResult,
	ext::PathExt,
};

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ExecMode {
	Edit,
	Server,
	Client,
}

impl ExecMode {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Edit => "edit",
			Self::Server => "server",
			Self::Client => "client",
		}
	}
}

/// Execute Luau code in Roblox Studio and return structured result, logs and traceback
#[derive(Parser)]
pub struct Exec {
	/// Luau code to execute (can be file path, or omit when using --file)
	#[arg()]
	code: Option<String>,

	/// Read Luau code to execute from a file
	#[arg(long = "file")]
	file: Option<PathBuf>,

	/// Session identifier
	#[arg()]
	session: Option<String>,

	/// Target execution context in Roblox Studio
	#[arg(short = 'm', long, value_enum, default_value_t = ExecMode::Edit)]
	mode: ExecMode,

	/// Timeout in seconds waiting for Studio execution result
	#[arg(short = 't', long, default_value_t = 15)]
	timeout: u64,

	/// Send code without waiting for return value or logs
	#[arg(long)]
	no_wait: bool,

	/// Skip Luau syntax pre-validation before sending
	#[arg(long, alias = "no-check")]
	no_validate: bool,

	/// Focus Roblox Studio window when executing code
	#[arg(short, long)]
	focus: bool,

	/// Launch Roblox Studio, run code and return the result
	#[arg(short, long)]
	standalone: bool,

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

impl Exec {
	pub fn main(self) -> Result<()> {
		let code = if let Some(file_path) = self.file {
			fs::read_to_string(file_path.resolve()?)?
		} else if let Some(raw_code) = self.code {
			if let Some(path) = Path::new(&raw_code)
				.resolve()
				.ok()
				.and_then(|path| path.exists().then_some(path))
			{
				fs::read_to_string(path)?
			} else {
				raw_code
			}
		} else {
			bail!("Provide Luau code as an argument or pass `--file <path>`");
		};

		if self.standalone {
			bail!("Standalone mode is not implemented yet");
		}

		let project_path = client_util::resolve_optional_project(self.project);
		let target = client_util::resolve_target(project_path.as_deref(), self.session, self.host, self.port)?;
		let timeout_ms = self.timeout.saturating_mul(1000).clamp(1000, 120_000);

		let exec_res = run_exec(
			&target,
			&code,
			self.mode.as_str(),
			timeout_ms,
			!self.no_wait,
			!self.no_validate,
			if cfg!(not(target_os = "windows")) {
				self.focus
			} else {
				false
			},
		)?;

		#[cfg(target_os = "windows")]
		if self.focus {
			crate::studio::focus(None)?;
		}

		if Cli::json() {
			println!("{}", serde_json::to_string_pretty(&exec_res)?);
			if !exec_res.ok {
				std::process::exit(1);
			}
			return Ok(());
		}

		for entry in &exec_res.logs {
			match entry.level.as_str() {
				"warn" => argon_warn!("[Studio warn] {}", entry.message),
				"error" => argon_error!("[Studio error] {}", entry.message),
				_ => argon_info!("[Studio] {}", entry.message),
			}
		}

		if exec_res.ok {
			if !exec_res.result.is_null() {
				argon_info!("Result: {}", exec_res.result);
			} else if self.no_wait {
				argon_info!("Code sent to Studio ({} mode)", exec_res.mode);
			} else {
				argon_info!(
					"Executed in Studio ({} mode, {}ms)",
					exec_res.mode,
					exec_res.duration_ms
				);
			}
		} else {
			let err = exec_res.error.as_deref().unwrap_or("Unknown Studio execution error");
			argon_error!("Execution failed ({} mode): {}", exec_res.mode, err);
			if let Some(tb) = &exec_res.traceback {
				eprintln!("{tb}");
			}
			std::process::exit(1);
		}

		Ok(())
	}
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Request<'a> {
	code: &'a str,
	focus: bool,
	mode: &'a str,
	timeout_ms: u64,
	wait: bool,
	validate: bool,
	rollback: bool,
}

pub fn run_exec(
	target: &client_util::TargetSession,
	code: &str,
	mode: &str,
	timeout_ms: u64,
	wait: bool,
	validate: bool,
	focus: bool,
) -> Result<ExecResult> {
	run_exec_with_rollback(target, code, mode, timeout_ms, wait, validate, focus, false)
}

#[allow(clippy::too_many_arguments)]
pub fn run_exec_with_rollback(
	target: &client_util::TargetSession,
	code: &str,
	mode: &str,
	timeout_ms: u64,
	wait: bool,
	validate: bool,
	focus: bool,
	rollback: bool,
) -> Result<ExecResult> {
	let url = format!("{}/exec", target.address);
	let body = rmp_serde::to_vec_named(&Request {
		code,
		focus,
		mode,
		timeout_ms,
		wait,
		validate,
		rollback,
	})?;

	let client = client_util::shared_client();
	let response = client_util::with_headers_timeout(
		client.post(url).header(CONTENT_TYPE, "application/msgpack").body(body),
		target,
		timeout_ms + 5000,
	)
	.send()?;

	let status = response.status();
	let text = response.text()?;

	if let Ok(parsed) = serde_json::from_str::<ExecResult>(&text) {
		return Ok(parsed);
	}

	if status.is_success() {
		Ok(ExecResult {
			request_id: String::new(),
			ok: true,
			error_code: None,
			result: serde_json::Value::String(text),
			logs: Vec::new(),
			error: None,
			traceback: None,
			mapped_stack: Vec::new(),
			mode: mode.to_owned(),
			duration_ms: 0,
		})
	} else {
		Ok(ExecResult {
			request_id: String::new(),
			ok: false,
			error_code: None,
			result: serde_json::Value::Null,
			logs: Vec::new(),
			error: Some(format!("HTTP {status}: {text}")),
			traceback: None,
			mapped_stack: Vec::new(),
			mode: mode.to_owned(),
			duration_ms: 0,
		})
	}
}
