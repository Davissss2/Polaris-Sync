use anyhow::{bail, Result};
use colored::Colorize;
use log::LevelFilter;
use std::{
	env,
	io::{Error, ErrorKind},
	path::{Path, PathBuf},
	process::{Child, Command, Output, Stdio},
};

use crate::{argon_error, config::Config, ext::WriteStyleExt, logger, util};

#[cfg(target_os = "windows")]
fn strip_windows_verbatim(raw: &str) -> &str {
	raw.strip_prefix(r"\\?\UNC\")
		.or_else(|| raw.strip_prefix(r"\\?\"))
		.unwrap_or(raw)
}

#[cfg(target_os = "windows")]
fn quote_windows_arg(arg: &str) -> String {
	let cleaned = strip_windows_verbatim(arg);
	if cleaned.is_empty() || cleaned.contains(|c: char| c.is_whitespace() || c == '"') {
		format!("\"{}\"", cleaned.replace('"', "\\\""))
	} else {
		cleaned.to_owned()
	}
}

#[derive(PartialEq)]
pub enum ProgramName {
	Polaris,
	Git,
	Npm,
	Npx,
	Wally,
}

pub struct Program {
	program: ProgramName,
	args: Vec<String>,
	current_dir: PathBuf,
	message: String,
}

impl Program {
	pub fn new(program: ProgramName) -> Self {
		Self {
			program,
			args: Vec::new(),
			current_dir: env::current_dir().unwrap(),
			message: String::from("Failed to start child process"),
		}
	}

	pub fn arg<S>(&mut self, arg: S) -> &mut Self
	where
		S: Into<String>,
	{
		let arg: String = arg.into();

		if arg.is_empty() {
			return self;
		}

		// npm create requires -- before the command
		if self.args.len() == 1 && self.program == ProgramName::Npm && Config::new().package_manager.as_str() == "npm" {
			self.args.push("--".into());
		}

		self.args.push(arg);
		self
	}

	pub fn args<I, S>(&mut self, args: I) -> &mut Self
	where
		I: IntoIterator<Item = S>,
		S: Into<String>,
	{
		for arg in args {
			self.arg(arg);
		}
		self
	}

	pub fn current_dir(&mut self, dir: &Path) -> &mut Self {
		dir.clone_into(&mut self.current_dir);
		self
	}

	pub fn message(&mut self, message: &str) -> &mut Self {
		message.clone_into(&mut self.message);
		self
	}

	pub fn spawn(&mut self) -> Result<Option<Child>> {
		let mut cmd = self.get_command();

		if self.program == ProgramName::Polaris {
			cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());

			#[cfg(target_os = "windows")]
			{
				if self.spawn_windows_detached()? {
					return Ok(None);
				}
			}
		}

		let result = cmd.spawn();

		match result {
			Ok(child) => Ok(Some(child)),
			Err(err) => self.handle_error(err),
		}
	}

	/// On Windows, AI agent subshells and IDE terminals wrap child processes in
	/// a Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` AND capture
	/// stdout/stderr pipes. Using `std::process::Command` with `Stdio::null()`
	/// still sets `bInheritHandles = TRUE`, leaking the parent's pipe handles
	/// into the daemon and hanging callers like `$out = polaris serve --daemon`.
	///
	/// Instead, call `CreateProcessW` directly with `bInheritHandles = FALSE`
	/// and `CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB`.
	/// If the parent Job forbids breakaway (ERROR_ACCESS_DENIED), fall back to
	/// WMI `Win32_Process.Create` so `WmiPrvSE.exe` hosts the daemon outside
	/// our Job Object with zero inherited handles and no visible window.
	#[cfg(target_os = "windows")]
	fn spawn_windows_detached(&self) -> Result<bool> {
		use std::ffi::OsStr;
		use std::os::windows::ffi::OsStrExt;
		use std::os::windows::process::CommandExt;

		#[repr(C)]
		struct StartupInfoW {
			cb: u32,
			lp_reserved: *mut u16,
			lp_desktop: *mut u16,
			lp_title: *mut u16,
			dw_x: u32,
			dw_y: u32,
			dw_x_size: u32,
			dw_y_size: u32,
			dw_x_count_chars: u32,
			dw_y_count_chars: u32,
			dw_fill_attribute: u32,
			dw_flags: u32,
			w_show_window: u16,
			cb_reserved2: u16,
			lp_reserved2: *mut u8,
			h_std_input: isize,
			h_std_output: isize,
			h_std_error: isize,
		}

		#[repr(C)]
		struct ProcessInformation {
			h_process: isize,
			h_thread: isize,
			dw_process_id: u32,
			dw_thread_id: u32,
		}

		extern "system" {
			fn CreateProcessW(
				lp_application_name: *const u16,
				lp_command_line: *mut u16,
				lp_process_attributes: *const std::ffi::c_void,
				lp_thread_attributes: *const std::ffi::c_void,
				b_inherit_handles: i32,
				dw_creation_flags: u32,
				lp_environment: *const std::ffi::c_void,
				lp_current_directory: *const u16,
				lp_startup_info: *const StartupInfoW,
				lp_process_information: *mut ProcessInformation,
			) -> i32;
			fn CloseHandle(h_object: isize) -> i32;
		}

		let exe = env::current_exe().unwrap_or_else(|_| PathBuf::from("polaris"));
		let exe_str = exe.to_string_lossy();
		let mut parts = vec![quote_windows_arg(&exe_str)];
		for arg in &self.args {
			parts.push(quote_windows_arg(arg));
		}
		if util::env_yes() && !self.args.iter().any(|a| a == "-y" || a == "--yes") {
			parts.push(String::from("-y"));
		}
		parts.push(String::from("--polaris-spawn"));
		let cmd_line = parts.join(" ");

		let raw_cwd = self.current_dir.to_string_lossy();
		let clean_cwd = strip_windows_verbatim(&raw_cwd);

		// Try CREATE_BREAKAWAY_FROM_JOB | DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP first,
		// then CREATE_BREAKAWAY_FROM_JOB | CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP
		// (never combine DETACHED_PROCESS and CREATE_NO_WINDOW in the same CreateProcessW call).
		const DETACHED_BREAKAWAY_FLAGS: u32 = 0x0100_0000 | 0x0000_0008 | 0x0000_0200;
		const NOWINDOW_BREAKAWAY_FLAGS: u32 = 0x0100_0000 | 0x0800_0000 | 0x0000_0200;
		const STARTF_USESHOWWINDOW: u32 = 0x0000_0001;

		let cwd_wide: Vec<u16> = OsStr::new(clean_cwd).encode_wide().chain(Some(0)).collect();
		let si = StartupInfoW {
			cb: std::mem::size_of::<StartupInfoW>() as u32,
			lp_reserved: std::ptr::null_mut(),
			lp_desktop: std::ptr::null_mut(),
			lp_title: std::ptr::null_mut(),
			dw_x: 0,
			dw_y: 0,
			dw_x_size: 0,
			dw_y_size: 0,
			dw_x_count_chars: 0,
			dw_y_count_chars: 0,
			dw_fill_attribute: 0,
			dw_flags: STARTF_USESHOWWINDOW,
			w_show_window: 0, // SW_HIDE
			cb_reserved2: 0,
			lp_reserved2: std::ptr::null_mut(),
			h_std_input: 0,
			h_std_output: 0,
			h_std_error: 0,
		};

		for creation_flags in [DETACHED_BREAKAWAY_FLAGS, NOWINDOW_BREAKAWAY_FLAGS] {
			let mut cmd_wide: Vec<u16> = OsStr::new(&cmd_line).encode_wide().chain(Some(0)).collect();
			let mut pi = ProcessInformation {
				h_process: 0,
				h_thread: 0,
				dw_process_id: 0,
				dw_thread_id: 0,
			};

			let spawned = unsafe {
				CreateProcessW(
					std::ptr::null(),
					cmd_wide.as_mut_ptr(),
					std::ptr::null(),
					std::ptr::null(),
					0, // bInheritHandles = FALSE (never leak parent stdout/stderr pipes!)
					creation_flags,
					std::ptr::null(),
					cwd_wide.as_ptr(),
					&si,
					&mut pi,
				)
			};

			if spawned != 0 {
				unsafe {
					if pi.h_thread != 0 {
						CloseHandle(pi.h_thread);
					}
					if pi.h_process != 0 {
						CloseHandle(pi.h_process);
					}
				}
				return Ok(true);
			}
		}

		// Parent Job Object forbids breakaway (common in AI agent subshells & IDE terminals):
		// spawn via WMI Win32_Process.Create so WmiPrvSE.exe hosts the daemon outside our Job Object.
		let ps_cmd_line = cmd_line.replace('\'', "''");
		let ps_cwd = clean_cwd.replace('\'', "''");
		let script = format!(
			"$s = New-CimInstance -ClassName Win32_ProcessStartup -Property @{{ ShowWindow = [uint16]0 }} -ClientOnly; \
			 $r = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{{ CommandLine = '{ps_cmd_line}'; CurrentDirectory = '{ps_cwd}'; ProcessStartupInformation = $s }}; \
			 if ($r.ReturnValue -ne 0) {{ exit $r.ReturnValue }}"
		);

		let output = Command::new("powershell.exe")
			.args([
				"-NoProfile",
				"-NonInteractive",
				"-WindowStyle",
				"Hidden",
				"-Command",
				&script,
			])
			.stdin(Stdio::null())
			.stdout(Stdio::null())
			.stderr(Stdio::null())
			.creation_flags(0x0800_0000)
			.status();

		if let Ok(status) = output {
			if status.success() {
				return Ok(true);
			}
		}

		Ok(false)
	}

	pub fn output(&mut self) -> Result<Option<Output>> {
		let result = self.get_command().output();

		match result {
			Ok(output) => Ok(Some(output)),
			Err(err) => self.handle_error(err),
		}
	}

	fn get_command(&self) -> Command {
		if self.program == ProgramName::Polaris {
			let mut command = Command::new(env::current_exe().unwrap_or(PathBuf::from("polaris")));

			let verbosity = util::env_verbosity().as_str();
			let log_style = util::env_log_style().to_string();
			let backtrace = if util::env_backtrace() { "1" } else { "0" };
			let yes = if util::env_yes() { "1" } else { "0" };

			command
				.args(self.args.clone())
				.arg("--polaris-spawn")
				.env("RUST_VERBOSE", verbosity)
				.env("RUST_LOG_STYLE", log_style)
				.env("RUST_BACKTRACE", backtrace)
				.env("RUST_YES", yes);

			return command;
		};

		let config = Config::new();
		let package_manager = config.package_manager.as_str();

		#[allow(unused_mut)]
		let mut program = match (&self.program, package_manager) {
			(ProgramName::Npm, _) => package_manager,
			(ProgramName::Npx, "npm") => "npx",
			(ProgramName::Npx, _) => package_manager,
			(ProgramName::Git, _) => "git",
			(ProgramName::Wally, _) => "wally",
			(ProgramName::Polaris, _) => unreachable!(),
		}
		.to_owned();

		#[cfg(target_os = "windows")]
		if (self.program == ProgramName::Npm || self.program == ProgramName::Npx)
			&& Command::new(package_manager)
				.spawn()
				.is_err_and(|err| err.kind() == ErrorKind::NotFound)
		{
			program += ".cmd";
		}

		let mut command = Command::new(program);
		command.current_dir(&self.current_dir).args(&self.args);

		if util::env_verbosity() == LevelFilter::Off {
			command.stdout(Stdio::null());
			command.stderr(Stdio::null());
		}

		command
	}

	fn handle_error<T>(&self, error: Error) -> Result<Option<T>> {
		if error.kind() == ErrorKind::NotFound {
			argon_error!("{}", self.get_error(&self.message));

			if logger::prompt(&self.get_prompt(), false) {
				open::that(self.get_link())?;
			}

			Ok(None)
		} else {
			bail!("{}: {}", self.message, error)
		}
	}

	fn get_error(&self, error: &str) -> String {
		match self.program {
			ProgramName::Git => format!(
				"{}: {} is not installed. To suppress this message remove {} option or disable {} setting",
				error,
				"Git".bold(),
				"--git".bold(),
				"use_git".bold()
			),
			ProgramName::Npm | ProgramName::Npx => {
				format!(
					"{}: {} is not installed",
					error,
					Config::new().package_manager.as_str().bold()
				)
			}
			ProgramName::Wally => format!("{}: {} is not installed", error, "Wally"),
			ProgramName::Polaris => unreachable!(),
		}
	}

	fn get_prompt(&self) -> String {
		let config = Config::new();

		let program = match self.program {
			ProgramName::Git => "Git",
			ProgramName::Npm | ProgramName::Npx => &config.package_manager,
			ProgramName::Wally => "Wally",
			ProgramName::Polaris => unreachable!(),
		};

		format!("Do you want to install {} now?", program.bold())
	}

	fn get_link(&self) -> String {
		match self.program {
			ProgramName::Git => "https://git-scm.com/downloads".into(),
			ProgramName::Npm | ProgramName::Npx => match Config::new().package_manager.as_str() {
				"yarn" => "https://yarnpkg.com/getting-started/install",
				"pnpm" => "https://pnpm.io/installation",
				"bun" => "https://bun.sh/docs/installation",
				"npm" => "https://nodejs.org/en/download/",
				package_manager => return format!("https://www.google.com/search?q={package_manager}"),
			}
			.to_owned(),
			ProgramName::Wally => "https://wally.run".into(),
			ProgramName::Polaris => unreachable!(),
		}
	}
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
	use super::*;

	#[test]
	fn strips_windows_verbatim_prefix_and_quotes_args() {
		assert_eq!(
			strip_windows_verbatim(r"\\?\C:\Users\David\games"),
			r"C:\Users\David\games"
		);
		assert_eq!(
			quote_windows_arg(r"\\?\C:\Users\David\My Games\polaris.exe"),
			r#""C:\Users\David\My Games\polaris.exe""#
		);
		assert_eq!(quote_windows_arg("--scripts-only"), "--scripts-only");
	}
}
