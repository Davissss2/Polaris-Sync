use anyhow::Result;
use roblox_install::RobloxStudio;
use std::{
	path::PathBuf,
	process::{Command, Stdio},
};

#[cfg(target_os = "windows")]
use std::{thread, time::Duration};

#[cfg(target_os = "windows")]
use winsafe::{co::SW, EnumWindows, HWND};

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

fn strip_studio_suffix(window_text: &str) -> &str {
	if let Some(pos) = window_text.rfind(" - Roblox Studio") {
		&window_text[..pos]
	} else {
		window_text
	}
}

fn title_matches_studio_window(window_text: &str, needle: &str) -> bool {
	if !window_text.contains("Roblox Studio") {
		return false;
	}
	let trimmed_needle = needle.trim();
	if trimmed_needle.is_empty() {
		return true;
	}
	let win_place = strip_studio_suffix(window_text).trim();
	let low_win = win_place.to_lowercase();
	let low_needle = trimmed_needle.to_lowercase();
	if low_win == low_needle || low_win.contains(&low_needle) || low_needle.contains(&low_win) {
		return true;
	}
	let norm_win = crate::plugin_target::normalize_place_name(win_place);
	let norm_needle = crate::plugin_target::normalize_place_name(trimmed_needle);
	if norm_needle.is_empty() {
		return false;
	}
	!norm_win.is_empty()
		&& (norm_win == norm_needle || norm_win.contains(&norm_needle) || norm_needle.contains(&norm_win))
}

fn is_exact_studio_title_match(window_text: &str, needle: &str) -> bool {
	if !window_text.contains("Roblox Studio") {
		return false;
	}
	let win_place = strip_studio_suffix(window_text).trim();
	if win_place.eq_ignore_ascii_case(needle.trim()) {
		return true;
	}
	let norm_win = crate::plugin_target::normalize_place_name(win_place);
	let norm_needle = crate::plugin_target::normalize_place_name(needle);
	!norm_needle.is_empty() && norm_win == norm_needle
}

#[cfg(target_os = "windows")]
fn list_studio_windows() -> Vec<(HWND, String)> {
	let mut found: Vec<(HWND, String)> = Vec::new();
	// Always return `true` from EnumWindows callback so Win32 never reports a
	// stale GetLastError() (such as ERROR_ACCESS_DENIED [5]) from early stop.
	let _ = EnumWindows(|hwnd| -> bool {
		if hwnd.IsWindowVisible() {
			if let Ok(text) = hwnd.GetWindowText() {
				if text.contains("Roblox Studio") {
					found.push((hwnd, text));
				}
			}
		}
		true
	});
	found
}

#[cfg(target_os = "windows")]
fn unlock_and_focus_hwnd(hwnd: &HWND) -> bool {
	if hwnd.IsIconic() {
		hwnd.ShowWindow(SW::RESTORE);
	}
	let _ = hwnd.BringWindowToTop();
	let _ = hwnd.SetForegroundWindow();
	if HWND::GetForegroundWindow().as_ref() == Some(hwnd) {
		return true;
	}

	// Windows foreground lock workaround: a synthetic Alt press/release permits
	// SetForegroundWindow without AttachThreadInput (which fails with [5] Access Denied across processes).
	for _ in 0..3 {
		if let Ok(mut kb) = keybd_event::KeyBondingInstance::new() {
			kb.has_alt(true);
			kb.launching();
		}
		if hwnd.IsIconic() {
			hwnd.ShowWindow(SW::RESTORE);
		}
		let _ = hwnd.BringWindowToTop();
		let _ = hwnd.SetForegroundWindow();
		thread::sleep(Duration::from_millis(50));
		if HWND::GetForegroundWindow().as_ref() == Some(hwnd) {
			return true;
		}
	}

	HWND::GetForegroundWindow().as_ref() == Some(hwnd)
}

#[allow(unused_variables)]
pub fn focus_candidates(candidates: &[String]) -> Result<String> {
	#[cfg(target_os = "macos")]
	{
		if !candidates.is_empty() {
			for cand in candidates {
				if cand.trim().is_empty() {
					continue;
				}
				let safe = cand.replace('"', "\\\"");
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
				if String::from_utf8_lossy(&out.stdout).contains("OK") {
					return Ok(cand.clone());
				}
			}
			anyhow::bail!("No Roblox Studio window matching any of {:?} was found", candidates);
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
			return Ok(String::from("Roblox Studio"));
		}
	}

	#[cfg(target_os = "windows")]
	{
		let mut windows = list_studio_windows();
		if windows.is_empty() {
			anyhow::bail!("Roblox Studio window not found");
		}

		let chosen_idx: Option<usize> = if candidates.is_empty() {
			if windows.len() == 1 {
				Some(0)
			} else {
				let titles: Vec<&str> = windows.iter().map(|(_, t)| t.as_str()).collect();
				anyhow::bail!(
					"Multiple Roblox Studio windows open ({}) and no target title provided: {:?}",
					windows.len(),
					titles
				);
			}
		} else {
			// Pass 1: exact normalized title match
			let mut matched: Option<usize> = None;
			for cand in candidates {
				if cand.trim().is_empty() {
					continue;
				}
				let exact: Vec<usize> = windows
					.iter()
					.enumerate()
					.filter(|(_, (_, t))| is_exact_studio_title_match(t, cand))
					.map(|(i, _)| i)
					.collect();
				if exact.len() == 1 {
					matched = Some(exact[0]);
					break;
				} else if exact.len() > 1 {
					let titles: Vec<&str> = exact.iter().map(|&i| windows[i].1.as_str()).collect();
					anyhow::bail!("Ambiguous Studio windows matching '{}': {:?}", cand, titles);
				}
			}
			// Pass 2: fuzzy/substring normalized match
			if matched.is_none() {
				for cand in candidates {
					if cand.trim().is_empty() {
						continue;
					}
					let hits: Vec<usize> = windows
						.iter()
						.enumerate()
						.filter(|(_, (_, t))| title_matches_studio_window(t, cand))
						.map(|(i, _)| i)
						.collect();
					if hits.len() == 1 {
						matched = Some(hits[0]);
						break;
					} else if hits.len() > 1 {
						let titles: Vec<&str> = hits.iter().map(|&i| windows[i].1.as_str()).collect();
						anyhow::bail!("Ambiguous Studio windows matching '{}': {:?}", cand, titles);
					}
				}
			}
			matched
		};

		let Some(idx) = chosen_idx else {
			let titles: Vec<&str> = windows.iter().map(|(_, t)| t.as_str()).collect();
			anyhow::bail!(
				"No Roblox Studio window matched {:?}. Open Studio windows: {:?}",
				candidates,
				titles
			);
		};

		let total_windows = windows.len();
		let (hwnd, matched_title) = windows.swap_remove(idx);
		let is_fg = unlock_and_focus_hwnd(&hwnd);
		if !is_fg && total_windows > 1 {
			anyhow::bail!(
				"Matched Studio window '{matched_title}', but Windows did not grant foreground focus while {total_windows} Studio windows are open (refusing to send shortcut into wrong window)"
			);
		}

		Ok(matched_title)
	}

	#[cfg(target_os = "linux")]
	{
		anyhow::bail!("This feature is not yet supported on Linux!");
	}
}

#[allow(unused_variables)]
pub fn focus(title: Option<String>) -> Result<()> {
	let candidates = match title {
		Some(t) if !t.trim().is_empty() => vec![t],
		_ => Vec::new(),
	};
	focus_candidates(&candidates).map(|_| ())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn matches_unicode_and_multi_studio_window_titles() {
		assert!(title_matches_studio_window(
			"☕ ¡Atracción de café! - Roblox Studio",
			"☕ ¡Atracción de café!"
		));
		assert!(is_exact_studio_title_match(
			"☕ ¡Atracción de café! - Roblox Studio",
			"☕ ¡Atracción de café!"
		));
		assert!(title_matches_studio_window("DeepCast - Roblox Studio", "DeepCast"));
		assert!(!title_matches_studio_window("CafeRush - Roblox Studio", "DeepCast"));
		assert!(!title_matches_studio_window(
			"DeepCast - Visual Studio Code",
			"DeepCast"
		));
	}
}
