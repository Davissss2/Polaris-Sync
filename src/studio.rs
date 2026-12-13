use anyhow::Result;
use roblox_install::RobloxStudio;
use std::{
	path::PathBuf,
	process::{Command, Stdio},
};

#[cfg(target_os = "windows")]
use winsafe::{co::SW, EnumWindows};

pub fn launch(path: Option<PathBuf>) -> Result<()> {
	let studio_path = RobloxStudio::locate()?.application_path().to_owned();

	Command::new(studio_path)
		.arg(path.unwrap_or_default())
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::null())
		.spawn()?;

	Ok(())
}

#[allow(unused_variables)]
pub fn is_running(title: Option<String>) -> Result<bool> {
	#[cfg(target_os = "macos")]
	{
		let output = Command::new("osascript")
				.args([
					"-e",
					"tell app \"System Events\" to get the title of every window of (processes whose background only is false)",
				])
				.output()?;

		let windows = String::from_utf8(output.stdout)?;

		if let Some(title) = title {
			Ok(windows.contains(&format!("{title} - Roblox Studio")))
		} else {
			Ok(windows.contains("Roblox Studio"))
		}
	}

	#[cfg(target_os = "windows")]
	{
		let is_studio_running = EnumWindows(|hwnd| -> bool {
			if !hwnd.IsWindowVisible() {
				return true;
			}

			if let Ok(text) = hwnd.GetWindowText() {
				if let Some(title) = &title {
					if text == format!("{} - Roblox Studio", title) {
						return false;
					}
				} else if text.contains("Roblox Studio") {
					return false;
				}
			}

			true
		})
		.is_err();

		Ok(is_studio_running)
	}

	#[cfg(target_os = "linux")]
	{
		anyhow::bail!("This feature is not yet supported on Linux!");
	}
}

#[allow(unused_variables)]
pub fn count_windows() -> Result<usize> {
	#[cfg(target_os = "windows")]
	{
		let mut count = 0usize;
		let _ = EnumWindows(|hwnd| -> bool {
			if hwnd.IsWindowVisible() {
				if let Ok(text) = hwnd.GetWindowText() {
					if text.contains("Roblox Studio") {
						count += 1;
					}
				}
			}
			true
		});
		Ok(count)
	}

	#[cfg(target_os = "macos")]
	{
		let output = Command::new("osascript")
			.args([
				"-e",
				r#"tell app "System Events" to count (windows of (processes whose name is "RobloxStudio"))"#,
			])
			.output()?;
		let raw = String::from_utf8_lossy(&output.stdout);
		Ok(raw.trim().parse::<usize>().unwrap_or(0))
	}

	#[cfg(target_os = "linux")]
	{
		Ok(0)
	}
}

#[cfg(target_os = "windows")]
fn title_matches_studio_window(window_text: &str, needle: &str) -> bool {
	if !window_text.contains("Roblox Studio") {
		return false;
	}
	let norm_win = window_text.to_lowercase();
	let norm_needle = crate::plugin_target::normalize_place_name(needle);
	if norm_needle.is_empty() {
		return true;
	}
	norm_win.contains(&norm_needle)
}

#[allow(unused_variables)]
pub fn focus(title: Option<String>) -> Result<()> {
	#[cfg(target_os = "macos")]
	{
		if let Some(title) = title {
			let safe = title.replace('"', "\\\"");
			let script = format!(
				r#"tell application "System Events"
					repeat with theProcess in processes whose name is "RobloxStudio"
						tell theProcess
							set windowList to windows whose name contains "{safe}"
							if (count of windowList) > 0 then
								set frontmost to true
								perform action "AXRaise" of window 1
								return "OK"
							end if
						end tell
					end repeat
				end tell
				return "NOT_FOUND""#
			);
			let out = Command::new("osascript").args(["-e", &script]).output()?;
			if !String::from_utf8_lossy(&out.stdout).contains("OK") {
				anyhow::bail!("No Roblox Studio window matching '{title}' was found");
			}
		} else {
			Command::new("osascript")
				.args([
					"-e",
					r#"tell application "System Events"
						tell process "RobloxStudio"
							set frontmost to true
							perform action "AXRaise" of window 1
						end tell
					end tell"#,
				])
				.output()?;
		}

		Ok(())
	}

	#[cfg(target_os = "windows")]
	{
		let mut focused = false;
		let result = EnumWindows(|hwnd| -> bool {
			if !hwnd.IsWindowVisible() {
				return true;
			}

			if let Ok(text) = hwnd.GetWindowText() {
				let matched = match &title {
					Some(t) => title_matches_studio_window(&text, t),
					None => text.contains("Roblox Studio"),
				};
				if matched {
					hwnd.SetForegroundWindow();
					hwnd.ShowWindow(SW::RESTORE);
					focused = true;
					return false;
				}
			}

			true
		});

		match result {
			Ok(()) => (),
			Err(err) => {
				if err.raw() != 0 {
					anyhow::bail!("Failed to focus Roblox Studio: {}", err)
				}
			}
		}

		if !focused {
			if let Some(t) = title {
				anyhow::bail!("No Roblox Studio window matching '{t}' was found");
			}
			anyhow::bail!("Roblox Studio window not found");
		}

		Ok(())
	}

	#[cfg(target_os = "linux")]
	{
		anyhow::bail!("This feature is not yet supported on Linux!");
	}
}
