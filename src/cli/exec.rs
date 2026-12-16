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
	/// Luau code to execute (or project path followed by code, or omit when using --file)
	#[arg()]
	code: Option<String>,

	/// Read Luau code to execute from a file
	#[arg(long = "file")]
	file: Option<PathBuf>,

	/// Session identifier (or Luau code when first positional arg is a project path)
	#[arg()]
	session: Option<String>,

	/// Target execution context in Roblox Studio
	#[arg(short = 'm', long, value_enum, default_value_t = ExecMode::Edit)]
	mode: ExecMode,

	/// Timeout in seconds waiting for Studio execution result (default: 15, max: 300; use 60-90+ for asset installers)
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

fn is_project_arg(path: &Path) -> bool {
	if path.is_dir() {
		return true;
	}
	path.is_file()
		&& path
			.file_name()
			.and_then(|n| n.to_str())
			.is_some_and(|n| n.ends_with(".project.json"))
}

fn resolve_exec_inputs(
	mut code_arg: Option<String>,
	file_arg: Option<PathBuf>,
	mut session_arg: Option<String>,
	mut project_arg: Option<PathBuf>,
) -> Result<(String, Option<String>, Option<PathBuf>)> {
	// Support `polaris exec <PROJECT> <code>` and `polaris exec <PROJECT> --file <script.luau>`
	// seamlessly, and NEVER call `fs::read_to_string` on a directory (which throws Windows os error 5).
	if project_arg.is_none() {
		if let Some(ref first) = code_arg {
			if let Ok(resolved) = Path::new(first).resolve() {
				if is_project_arg(&resolved) {
					if file_arg.is_some() {
						project_arg = Some(resolved);
						code_arg = None;
					} else if let Some(second) = session_arg.take() {
						project_arg = Some(resolved);
						code_arg = Some(second);
					} else {
						bail!(
							"Argument '{}' is a project/directory, not a Luau script. Pass Luau code after it (e.g. `polaris exec {} \"return 1\"`) or use `--file <script.luau>`.",
							first,
							first
						);
					}
				}
			}
		}
	}

	let code = if let Some(file_path) = file_arg {
		let resolved = file_path.resolve()?;
		if resolved.is_dir() {
			bail!(
				"`--file {}` points to a directory, not a Luau script file.",
				resolved.display()
			);
		}
		fs::read_to_string(&resolved)?
	} else if let Some(raw_code) = code_arg {
		if let Some(path) = Path::new(&raw_code)
			.resolve()
			.ok()
			.and_then(|path| path.is_file().then_some(path))
		{
			fs::read_to_string(path)?
		} else if Path::new(&raw_code).resolve().ok().is_some_and(|path| path.is_dir()) {
			bail!(
				"Argument '{}' is a directory, not a Luau script. Pass `--project {}` or provide Luau code / `--file <script.luau>`.",
				raw_code,
				raw_code
			);
		} else {
			raw_code
		}
	} else {
		bail!("Provide Luau code as an argument or pass `--file <path>`");
	};

	Ok((code, session_arg, project_arg))
}

impl Exec {
	pub fn main(self) -> Result<()> {
		let (code, session, project) = resolve_exec_inputs(self.code, self.file, self.session, self.project)?;

		if self.standalone {
			bail!("Standalone mode is not implemented yet");
		}

		let project_path = client_util::resolve_optional_project(project);
		let target = client_util::resolve_target(project_path.as_deref(), session, self.host, self.port)?;
		let timeout_ms = normalize_exec_timeout_ms(self.timeout);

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
		timeout_ms.saturating_add(7_500),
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

pub use crate::constants::MAX_EXEC_TIMEOUT_MS;

pub fn normalize_exec_timeout_ms(timeout_secs: u64) -> u64 {
	timeout_secs.saturating_mul(1000).clamp(1000, MAX_EXEC_TIMEOUT_MS)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn parses_timeout_flag_and_clamps_up_to_300s() {
		let parsed = Exec::try_parse_from(["exec", "return 1", "--timeout", "90"]).unwrap();
		assert_eq!(parsed.timeout, 90);
		assert_eq!(normalize_exec_timeout_ms(parsed.timeout), 90_000);

		let default_exec = Exec::try_parse_from(["exec", "return 1"]).unwrap();
		assert_eq!(default_exec.timeout, 15);
		assert_eq!(normalize_exec_timeout_ms(default_exec.timeout), 15_000);

		let short_flag = Exec::try_parse_from(["exec", "--file", "install.luau", "-t", "600"]).unwrap();
		assert_eq!(normalize_exec_timeout_ms(short_flag.timeout), 300_000);
		assert_eq!(normalize_exec_timeout_ms(0), 1_000);
	}

	#[test]
	fn positional_project_dir_does_not_fail_with_access_denied() {
		let dir = std::env::temp_dir().join(format!("polaris_exec_dir_test_{}", std::process::id()));
		let _ = fs::create_dir_all(&dir);
		let dir_str = dir.to_string_lossy().to_string();

		// `polaris exec <projectDir> --mode edit "return 42"`
		let parsed = Exec::try_parse_from(["exec", &dir_str, "--mode", "edit", "return 42"]).unwrap();
		let (code, session, project) =
			resolve_exec_inputs(parsed.code, parsed.file, parsed.session, parsed.project).unwrap();
		assert_eq!(code, "return 42");
		assert!(session.is_none());
		assert!(project.is_some());

		// Directory alone produces a clear error rather than Windows os error 5
		let err = resolve_exec_inputs(Some(dir_str.clone()), None, None, None).unwrap_err();
		assert!(err.to_string().contains("directory"));

		// `--file <dir>` produces a clear error rather than Windows os error 5
		let err2 = resolve_exec_inputs(None, Some(dir.clone()), None, None).unwrap_err();
		assert!(err2.to_string().contains("directory"));

		let _ = fs::remove_dir_all(&dir);
	}
}
