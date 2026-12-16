use anyhow::{bail, Result};
use clap::Parser;
use colored::Colorize;
use serde::{Deserialize, Serialize};
use std::{
	env,
	path::{Path, PathBuf},
	process::Command,
};

use crate::{
	argon_error, argon_info, argon_warn,
	cli::Cli,
	config::Config,
	core::Core,
	ext::PathExt,
	luau_check::{self, LintWarning, SyntaxIssue},
	project::{self, Project},
};

/// Pre-validate Luau syntax for a file or an entire Polaris project offline (with optional luau-analyze typechecking)
#[derive(Parser)]
pub struct Check {
	/// Project directory, project file, or single .luau/.lua file
	#[arg()]
	target: Option<PathBuf>,

	/// Run external `luau-analyze` (or `luau-lsp analyze`) typechecker to catch require/field/method typos before Play
	#[arg(long)]
	typecheck: bool,

	/// Optional sourcemap.json path to pass to the typechecker (auto-generated if omitted)
	#[arg(long)]
	sourcemap: Option<PathBuf>,

	/// Run Rust roblox-brain trap detector (GetDataStore without IsStudio, :InvokeClient, Lighting.Technology=, legacy wait/spawn/delay)
	#[arg(long = "lint-traps")]
	lint_traps: bool,

	/// Fail with non-zero exit code if `--lint-traps` finds any traps
	#[arg(long = "fail-on-traps")]
	fail_on_traps: bool,

	/// Restrict typecheck (and lint traps) to git-changed / untracked `.luau` files (ignores untouched legacy debt)
	#[arg(long = "changed-only")]
	changed_only: bool,

	/// Optional git base ref for `--changed-only` (e.g. `origin/main` or `HEAD~1`; default: uncommitted changes)
	#[arg(long = "base-ref")]
	base_ref: Option<String>,

	/// Baseline JSON file of known typecheck diagnostics to suppress (only NEW errors fail)
	#[arg(long = "baseline")]
	baseline: Option<PathBuf>,

	/// Write/refresh the typecheck baseline JSON file (defaults to `.polaris/typecheck-baseline.json`)
	#[arg(long = "update-baseline")]
	update_baseline: bool,

	/// Compact one-line-per-diagnostic output (`file:line: [code] message`)
	#[arg(long)]
	compact: bool,
}

#[derive(Debug, Clone, Default)]
pub struct TypecheckFilter {
	pub changed_only: bool,
	pub base_ref: Option<String>,
	pub baseline: Option<PathBuf>,
	pub update_baseline: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TypecheckDiagnostic {
	pub file: String,
	pub line: usize,
	pub column: usize,
	pub severity: String,
	pub code: String,
	pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TypecheckReport {
	pub ran: bool,
	pub available: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub binary: Option<String>,
	pub error_count: usize,
	pub warning_count: usize,
	#[serde(default, skip_serializing_if = "is_zero")]
	pub baselined_count: usize,
	#[serde(default, skip_serializing_if = "is_zero")]
	pub filtered_out_count: usize,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub changed_files: Vec<String>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub diagnostics: Vec<TypecheckDiagnostic>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub message: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckReport {
	pub ok: bool,
	pub issue_count: usize,
	#[serde(default)]
	pub syntax_issue_count: usize,
	#[serde(default)]
	pub typecheck_error_count: usize,
	pub issues: Vec<SyntaxIssue>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub warnings: Vec<LintWarning>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub traps: Vec<LintWarning>,
	#[serde(default, skip_serializing_if = "is_zero")]
	pub trap_count: usize,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub typecheck: Option<TypecheckReport>,
}

fn is_zero(n: &usize) -> bool {
	*n == 0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AnalyzerKind {
	LuauAnalyze,
	LuauLsp,
}

fn is_client_script_path(path: &Path) -> bool {
	let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
	name.ends_with(".client.luau") || name.ends_with(".client.lua")
}

impl Check {
	pub fn main(self) -> Result<()> {
		let filter = TypecheckFilter {
			changed_only: self.changed_only,
			base_ref: self.base_ref,
			baseline: self.baseline,
			update_baseline: self.update_baseline,
		};
		let report = run_check_filtered(
			self.target,
			None,
			false,
			self.typecheck || filter.update_baseline,
			self.sourcemap,
			self.lint_traps,
			self.fail_on_traps,
			&filter,
		)?;

		if self.compact && !Cli::json() {
			for issue in &report.issues {
				println!(
					"{}:{}: [syntax] {}",
					issue.file.as_deref().unwrap_or("<script>"),
					issue.line,
					issue.message
				);
			}
			if let Some(ref tc) = report.typecheck {
				for diag in &tc.diagnostics {
					println!("{}:{}: [{}] {}", diag.file, diag.line, diag.code, diag.message);
				}
			}
			for trap in &report.traps {
				println!(
					"{}:{}: [{}] {}",
					trap.file.as_deref().unwrap_or("<script>"),
					trap.line,
					trap.rule,
					trap.message
				);
			}
			println!(
				"{} check syntax={} typecheck={} traps={}",
				if report.ok { "OK" } else { "ERR" },
				report.syntax_issue_count,
				report.typecheck_error_count,
				report.trap_count
			);
			if !report.ok {
				std::process::exit(1);
			}
			return Ok(());
		}

		if Cli::json() {
			println!("{}", serde_json::to_string_pretty(&report)?);
			if !report.ok {
				std::process::exit(1);
			}
			return Ok(());
		}

		if let Some(ref tc) = report.typecheck {
			if !tc.available {
				argon_warn!(
					"Typecheck skipped: {}",
					tc.message.as_deref().unwrap_or("luau-analyze not installed")
				);
			} else {
				for diag in &tc.diagnostics {
					if diag.severity == "error" {
						argon_error!(
							"[typecheck:{}] {}:{}:{}: {}",
							diag.code,
							diag.file,
							diag.line,
							diag.column,
							diag.message
						);
					} else {
						argon_warn!(
							"[typecheck:{}] {}:{}:{}: {}",
							diag.code,
							diag.file,
							diag.line,
							diag.column,
							diag.message
						);
					}
				}
			}
		}

		for trap in &report.traps {
			argon_warn!(
				"[{}] {}:{}: {}",
				trap.rule,
				trap.file.as_deref().unwrap_or("<script>"),
				trap.line,
				trap.message
			);
		}

		if report.ok {
			if report.trap_count > 0 {
				argon_info!("Luau check passed (0 errors, {} trap warning(s)).", report.trap_count);
			} else {
				argon_info!("Luau check passed (0 errors).");
			}
		} else {
			for issue in &report.issues {
				argon_error!(
					"{}:{}:{}: {}",
					issue.file.as_deref().unwrap_or("<script>"),
					issue.line,
					issue.column,
					issue.message
				);
			}
			std::process::exit(1);
		}

		Ok(())
	}
}

#[allow(dead_code)]
pub fn run_check(target: Option<PathBuf>) -> Result<CheckReport> {
	run_check_fast(target, false)
}

#[allow(dead_code)]
pub fn run_check_with_options(
	target: Option<PathBuf>,
	files: Option<&[PathBuf]>,
	use_daemon: bool,
	typecheck: bool,
	sourcemap: Option<PathBuf>,
) -> Result<CheckReport> {
	run_check_full(target, files, use_daemon, typecheck, sourcemap, false, false)
}

pub fn run_check_full(
	target: Option<PathBuf>,
	files: Option<&[PathBuf]>,
	use_daemon: bool,
	typecheck: bool,
	sourcemap: Option<PathBuf>,
	lint_traps: bool,
	fail_on_traps: bool,
) -> Result<CheckReport> {
	run_check_filtered(
		target,
		files,
		use_daemon,
		typecheck,
		sourcemap,
		lint_traps,
		fail_on_traps,
		&TypecheckFilter::default(),
	)
}

#[allow(clippy::too_many_arguments)]
pub fn run_check_filtered(
	target: Option<PathBuf>,
	files: Option<&[PathBuf]>,
	use_daemon: bool,
	typecheck: bool,
	sourcemap: Option<PathBuf>,
	lint_traps: bool,
	fail_on_traps: bool,
	filter: &TypecheckFilter,
) -> Result<CheckReport> {
	let changed_paths: Option<Vec<PathBuf>> = if filter.changed_only && files.is_none() {
		let root = resolve_check_root(target.as_deref());
		Some(collect_git_changed_luau_files(&root, filter.base_ref.as_deref()))
	} else {
		None
	};

	let effective_files: Option<&[PathBuf]> = match (files, changed_paths.as_deref()) {
		(Some(f), _) => Some(f),
		(None, Some(c)) => Some(c),
		(None, None) => None,
	};

	let mut report = if let Some(file_list) = effective_files {
		if file_list.is_empty() && filter.changed_only {
			CheckReport {
				ok: true,
				issue_count: 0,
				syntax_issue_count: 0,
				typecheck_error_count: 0,
				issues: Vec::new(),
				warnings: Vec::new(),
				traps: Vec::new(),
				trap_count: 0,
				typecheck: None,
			}
		} else {
			run_check_files(file_list)?
		}
	} else {
		run_check_fast(target.clone(), use_daemon)?
	};
	report.syntax_issue_count = report.issues.len();

	if lint_traps {
		let traps = if filter.changed_only && changed_paths.as_ref().is_some_and(Vec::is_empty) {
			Vec::new()
		} else {
			collect_roblox_traps(target.as_deref(), effective_files)
		};
		report.trap_count = traps.len();
		report.traps = traps;
		if fail_on_traps && report.trap_count > 0 {
			report.ok = false;
			report.issue_count = report.syntax_issue_count + report.typecheck_error_count + report.trap_count;
		}
	}

	if typecheck {
		let explicit_files: Vec<PathBuf> = match files {
			Some(list) => list.to_vec(),
			None => Vec::new(),
		};
		let tc = run_luau_typecheck_filtered(
			target.as_deref(),
			&explicit_files,
			sourcemap.as_deref(),
			filter,
			changed_paths.as_deref(),
		);
		report.typecheck_error_count = tc.error_count;
		if tc.ran && tc.error_count > 0 {
			report.ok = false;
			report.issue_count = report.syntax_issue_count
				+ report.typecheck_error_count
				+ if fail_on_traps { report.trap_count } else { 0 };
		}
		report.typecheck = Some(tc);
	}

	Ok(report)
}

fn collect_roblox_traps(target: Option<&Path>, files: Option<&[PathBuf]>) -> Vec<LintWarning> {
	let mut scan_files: Vec<PathBuf> = Vec::new();
	let mut base_dir: Option<PathBuf> = None;

	if let Some(list) = files {
		for p in list {
			let resolved = p.resolve().unwrap_or_else(|_| p.clone());
			if resolved.is_file() {
				scan_files.push(resolved);
			}
		}
	} else if let Some(t) = target {
		let resolved = t.resolve().unwrap_or_else(|_| t.to_path_buf());
		if resolved.is_file()
			&& resolved
				.extension()
				.and_then(|e| e.to_str())
				.is_some_and(|e| e == "luau" || e == "lua")
		{
			scan_files.push(resolved);
		} else if let Ok(proj_path) = project::resolve(resolved) {
			if proj_path.exists() {
				let root = proj_path.get_parent().to_path_buf();
				base_dir = Some(root.clone());
				let src = root.join("src");
				if src.is_dir() {
					collect_luau_files_recursive(&src, &mut scan_files);
				} else {
					collect_luau_files_recursive(&root, &mut scan_files);
				}
			}
		}
	} else if let Ok(proj_path) = project::resolve(PathBuf::new()) {
		if proj_path.exists() {
			let root = proj_path.get_parent().to_path_buf();
			base_dir = Some(root.clone());
			let src = root.join("src");
			if src.is_dir() {
				collect_luau_files_recursive(&src, &mut scan_files);
			} else {
				collect_luau_files_recursive(&root, &mut scan_files);
			}
		}
	}

	let lint_root = base_dir.clone().unwrap_or_else(|| resolve_check_root(target));
	let lint_cfg = crate::config::load_lint_config(&lint_root);

	let mut out = Vec::new();
	for path in scan_files {
		if let Ok(source) = std::fs::read_to_string(&path) {
			let label = base_dir
				.as_ref()
				.and_then(|b| path.strip_prefix(b).ok())
				.unwrap_or(&path)
				.to_string_lossy()
				.replace('\\', "/");
			out.extend(luau_check::lint_roblox_traps_with_config(
				&source,
				Some(&label),
				&lint_cfg.ignore,
				lint_cfg.rig.as_deref(),
			));
		}
	}
	out
}

/// Validates a specific list of `.luau`/`.lua` files directly without building a full Core tree.
pub fn run_check_files(files: &[PathBuf]) -> Result<CheckReport> {
	let mut issues = Vec::new();
	let mut warnings = Vec::new();
	for path in files {
		let resolved = path.resolve().unwrap_or_else(|_| path.clone());
		if !resolved.exists() {
			issues.push(SyntaxIssue {
				file: Some(path.to_string_lossy().to_string()),
				line: 0,
				column: 0,
				message: String::from("File not found"),
			});
			continue;
		}
		let label = path.to_string_lossy().to_string();
		if let Ok(source) = std::fs::read_to_string(&resolved) {
			issues.extend(luau_check::validate_luau(&source, Some(&label)));
			warnings.extend(luau_check::lint_luau_source(
				&source,
				Some(&label),
				is_client_script_path(&resolved),
			));
		} else {
			issues.extend(luau_check::validate_luau_file(&resolved));
		}
	}
	Ok(CheckReport {
		ok: issues.is_empty(),
		issue_count: issues.len(),
		syntax_issue_count: issues.len(),
		typecheck_error_count: 0,
		issues,
		warnings,
		typecheck: None,
		traps: Vec::new(),
		trap_count: 0,
	})
}

/// Offline or daemon-accelerated syntax check. When `use_daemon` is true and a healthy
/// daemon is already serving the project, queries `/check` on the in-memory tree in ~2ms
/// (returning both syntax issues and Roblox lint warnings) instead of rebuilding from disk.
pub fn run_check_fast(target: Option<PathBuf>, use_daemon: bool) -> Result<CheckReport> {
	if let Some(ref path) = target {
		let resolved = path.resolve()?;
		if resolved.is_file()
			&& resolved
				.extension()
				.and_then(|e| e.to_str())
				.is_some_and(|e| e == "luau" || e == "lua")
		{
			let label = resolved.to_string_lossy().to_string();
			let issues = luau_check::validate_luau_file(&resolved);
			let warnings = std::fs::read_to_string(&resolved)
				.map(|s| luau_check::lint_luau_source(&s, Some(&label), is_client_script_path(&resolved)))
				.unwrap_or_default();
			return Ok(CheckReport {
				ok: issues.is_empty(),
				issue_count: issues.len(),
				syntax_issue_count: issues.len(),
				typecheck_error_count: 0,
				issues,
				warnings,
				typecheck: None,
				traps: Vec::new(),
				trap_count: 0,
			});
		}
	}

	let project_path = project::resolve(target.unwrap_or_default())?;
	Config::load_workspace(project_path.get_parent());

	if !project_path.exists() {
		bail!(
			"No project files found in {}",
			project_path.get_parent().to_string().bold()
		);
	}

	if use_daemon {
		if let Ok(target_session) = crate::cli::client_util::resolve_target(Some(&project_path), None, None, None) {
			let client = crate::cli::client_util::shared_client();
			if let Ok(resp) = crate::cli::client_util::with_headers_timeout(
				client.get(format!("{}/check", target_session.address)),
				&target_session,
				3000,
			)
			.send()
			{
				if resp.status().is_success() {
					if let Ok(mut report) = resp.json::<CheckReport>() {
						report.syntax_issue_count = report.issues.len();
						return Ok(report);
					}
				}
			}
			// Fallback for older daemons without `/check`
			if let Some(status) = crate::cli::client_util::fetch_daemon_status(&target_session) {
				if status.validate_luau {
					let issues = status.validation_errors;
					return Ok(CheckReport {
						ok: issues.is_empty(),
						issue_count: issues.len(),
						syntax_issue_count: issues.len(),
						typecheck_error_count: 0,
						issues,
						warnings: Vec::new(),
						typecheck: None,
						traps: Vec::new(),
						trap_count: 0,
					});
				}
			}
		}
	}

	let project = Project::load(&project_path)?;
	let core = Core::new(project, false)?;
	let issues = core.validate_project_luau();
	let warnings = core.lint_project_luau();

	Ok(CheckReport {
		ok: issues.is_empty(),
		issue_count: issues.len(),
		syntax_issue_count: issues.len(),
		typecheck_error_count: 0,
		issues,
		warnings,
		typecheck: None,
		traps: Vec::new(),
		trap_count: 0,
	})
}

fn find_in_path(name: &str) -> Option<PathBuf> {
	let path_var = env::var_os("PATH")?;
	for dir in env::split_paths(&path_var) {
		let candidate = dir.join(name);
		if candidate.is_file() {
			return Some(candidate);
		}
		#[cfg(target_os = "windows")]
		{
			let exe = dir.join(format!("{name}.exe"));
			if exe.is_file() {
				return Some(exe);
			}
		}
	}
	None
}

fn find_luau_analyzer() -> Option<(PathBuf, AnalyzerKind)> {
	if let Ok(custom) = env::var("POLARIS_LUAU_ANALYZE") {
		let p = PathBuf::from(custom);
		if p.is_file() {
			let kind = if p
				.file_name()
				.and_then(|s| s.to_str())
				.is_some_and(|s| s.to_ascii_lowercase().contains("luau-lsp"))
			{
				AnalyzerKind::LuauLsp
			} else {
				AnalyzerKind::LuauAnalyze
			};
			return Some((p, kind));
		}
	}

	if let Some(p) = find_in_path("luau-analyze") {
		return Some((p, AnalyzerKind::LuauAnalyze));
	}
	if let Some(p) = find_in_path("luau-lsp") {
		return Some((p, AnalyzerKind::LuauLsp));
	}

	let mut extra_dirs: Vec<PathBuf> = Vec::new();
	if let Some(home) = directories::UserDirs::new().map(|u| u.home_dir().to_path_buf()) {
		extra_dirs.push(home.join(".rokit").join("bin"));
		extra_dirs.push(home.join(".aftman").join("bin"));
		extra_dirs.push(home.join(".foreman").join("bin"));
		extra_dirs.push(home.join(".cargo").join("bin"));
	}
	if let Some(base) = directories::BaseDirs::new() {
		extra_dirs.push(base.data_local_dir().join("Polaris").join("bin"));
	}

	#[cfg(target_os = "windows")]
	let names = [
		("luau-analyze.exe", AnalyzerKind::LuauAnalyze),
		("luau-lsp.exe", AnalyzerKind::LuauLsp),
	];
	#[cfg(not(target_os = "windows"))]
	let names = [
		("luau-analyze", AnalyzerKind::LuauAnalyze),
		("luau-lsp", AnalyzerKind::LuauLsp),
	];

	for (bin_name, kind) in names {
		for dir in &extra_dirs {
			let cand = dir.join(bin_name);
			if cand.is_file() {
				return Some((cand, kind));
			}
		}
	}

	None
}

fn collect_luau_files_recursive(dir: &Path, out: &mut Vec<PathBuf>) {
	let Ok(entries) = std::fs::read_dir(dir) else {
		return;
	};
	for entry in entries.flatten() {
		let path = entry.path();
		let name = entry.file_name();
		let name_str = name.to_string_lossy();
		if path.is_dir() {
			if matches!(
				name_str.as_ref(),
				".git" | "node_modules" | "target" | "Packages" | "DevPackages" | "_Index"
			) {
				continue;
			}
			collect_luau_files_recursive(&path, out);
		} else if path
			.extension()
			.and_then(|e| e.to_str())
			.is_some_and(|e| e == "luau" || e == "lua")
		{
			out.push(path);
		}
	}
}

/// Parses output lines from `luau-analyze` or `luau-lsp analyze` (plain or default format):
/// - `path/to/file.luau(12,5-14): TypeError: Key 'foo' not found`
/// - `path/to/file.luau(12,5): Warning: Unused variable`
/// - `path/to/file.luau:12:5: TypeError: ...`
pub fn parse_luau_analyze_output(output: &str) -> Vec<TypecheckDiagnostic> {
	let mut diags = Vec::new();
	for raw_line in output.lines() {
		let line = raw_line.trim();
		if line.is_empty() {
			continue;
		}
		if let Some(d) = parse_paren_diagnostic(line).or_else(|| parse_colon_diagnostic(line)) {
			diags.push(d);
		}
	}
	diags
}

fn classify_diag_severity(code: &str) -> String {
	let low = code.to_ascii_lowercase();
	if low.contains("warn") || low.contains("lint") || low.contains("unused") || low.contains("deprecated") {
		String::from("warning")
	} else {
		String::from("error")
	}
}

fn split_code_and_message(rest: &str) -> (&str, &str) {
	// Strip optional leading `(W0) ` / `(E0) ` tag emitted by luau-lsp
	let cleaned = if let Some(after_open) = rest.strip_prefix('(') {
		if let Some(close_idx) = after_open.find(") ") {
			let tag = &after_open[..close_idx];
			if !tag.is_empty() && tag.chars().all(|c| c.is_ascii_alphanumeric()) {
				after_open[close_idx + 2..].trim()
			} else {
				rest
			}
		} else {
			rest
		}
	} else {
		rest
	};

	match cleaned.find(": ") {
		Some(idx) if idx > 0 && !cleaned[..idx].contains(' ') => (cleaned[..idx].trim(), cleaned[idx + 2..].trim()),
		Some(idx)
			if cleaned[..idx].starts_with("SyntaxError")
				|| cleaned[..idx].starts_with("TypeError")
				|| cleaned[..idx].starts_with("Lint") =>
		{
			(cleaned[..idx].trim(), cleaned[idx + 2..].trim())
		}
		_ => ("TypeError", cleaned),
	}
}

fn parse_paren_diagnostic(line: &str) -> Option<TypecheckDiagnostic> {
	let sep_idx = line.find("): ")?;
	let before_close = &line[..sep_idx];
	let open_idx = before_close.rfind('(')?;
	let file = before_close[..open_idx].trim();
	if file.is_empty() {
		return None;
	}
	let loc = &before_close[open_idx + 1..];
	let mut parts = loc.split(',');
	let line_num = parts.next()?.trim().parse::<usize>().ok()?;
	let col_part = parts.next()?.trim();
	let col_num = col_part
		.split('-')
		.next()
		.unwrap_or(col_part)
		.trim()
		.parse::<usize>()
		.unwrap_or(1);

	let rest = line[sep_idx + 3..].trim();
	let (code, message) = split_code_and_message(rest);

	Some(TypecheckDiagnostic {
		file: file.to_owned(),
		line: line_num,
		column: col_num,
		severity: classify_diag_severity(code),
		code: code.to_owned(),
		message: message.to_owned(),
	})
}

fn parse_colon_diagnostic(line: &str) -> Option<TypecheckDiagnostic> {
	// Skip Windows drive letter prefix like `C:\`
	let search_start = if line.len() >= 2 && line.as_bytes()[1] == b':' {
		2
	} else {
		0
	};
	let first_colon = line[search_start..].find(':')? + search_start;
	let file = line[..first_colon].trim();
	if file.is_empty() {
		return None;
	}
	let after_file = &line[first_colon + 1..];
	let second_colon = after_file.find(':')?;
	let line_num = after_file[..second_colon].trim().parse::<usize>().ok()?;
	let after_line = &after_file[second_colon + 1..];

	let (col_num, rest) = if let Some(third_colon) = after_line.find(':') {
		let col_token = after_line[..third_colon].trim();
		let col_start = col_token.split('-').next().unwrap_or(col_token).trim();
		if let Ok(c) = col_start.parse::<usize>() {
			(c, after_line[third_colon + 1..].trim())
		} else {
			(1, after_line.trim())
		}
	} else {
		(1, after_line.trim())
	};

	let (code, message) = split_code_and_message(rest);

	Some(TypecheckDiagnostic {
		file: file.to_owned(),
		line: line_num,
		column: col_num,
		severity: classify_diag_severity(code),
		code: code.to_owned(),
		message: message.to_owned(),
	})
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
struct BaselineKey {
	file: String,
	code: String,
	message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TypecheckBaseline {
	version: u32,
	entries: Vec<BaselineKey>,
}

fn normalize_diag_path(raw: &str, work_dir: Option<&Path>) -> String {
	let cleaned = raw.trim().replace('\\', "/");
	let cleaned = cleaned.strip_prefix("./").unwrap_or(&cleaned).to_owned();
	if let Some(wd) = work_dir {
		let wd_norm = wd
			.to_string_lossy()
			.replace('\\', "/")
			.trim_start_matches("//?/")
			.trim_end_matches('/')
			.to_owned();
		let low_c = cleaned.trim_start_matches("//?/").to_ascii_lowercase();
		let low_w = format!("{}/", wd_norm.to_ascii_lowercase());
		if low_c.starts_with(&low_w) {
			return cleaned.trim_start_matches("//?/")[wd_norm.len() + 1..].to_owned();
		}
	}
	cleaned
}

fn resolve_check_root(target: Option<&Path>) -> PathBuf {
	if let Some(t) = target {
		let resolved = t.resolve().unwrap_or_else(|_| t.to_path_buf());
		if resolved.is_file() {
			return resolved
				.parent()
				.map(Path::to_path_buf)
				.unwrap_or_else(|| env::current_dir().unwrap_or_default());
		}
		if let Ok(proj) = project::resolve(resolved.clone()) {
			if proj.exists() {
				return proj.get_parent().to_path_buf();
			}
		}
		if resolved.is_dir() {
			return resolved;
		}
	}
	if let Ok(proj) = project::resolve(PathBuf::new()) {
		if proj.exists() {
			return proj.get_parent().to_path_buf();
		}
	}
	env::current_dir().unwrap_or_default()
}

fn is_luau_path(p: &Path) -> bool {
	p.extension()
		.and_then(|e| e.to_str())
		.is_some_and(|e| e.eq_ignore_ascii_case("luau") || e.eq_ignore_ascii_case("lua"))
}

fn collect_git_changed_luau_files(root_dir: &Path, base_ref: Option<&str>) -> Vec<PathBuf> {
	let top_out = Command::new("git")
		.args(["rev-parse", "--show-toplevel"])
		.current_dir(root_dir)
		.output();
	let Ok(top_out) = top_out else {
		return Vec::new();
	};
	if !top_out.status.success() {
		return Vec::new();
	}
	let git_root = PathBuf::from(String::from_utf8_lossy(&top_out.stdout).trim());
	let canon_root = root_dir.canonicalize().unwrap_or_else(|_| root_dir.to_path_buf());
	let mut set: std::collections::BTreeSet<PathBuf> = std::collections::BTreeSet::new();

	let mut push_rel = |rel: &str| {
		let trimmed = rel.trim().trim_matches('"');
		if trimmed.is_empty() {
			return;
		}
		let full = git_root.join(trimmed);
		if full.is_file() && is_luau_path(&full) {
			let canon = full.canonicalize().unwrap_or_else(|_| full.clone());
			if canon.starts_with(&canon_root) {
				set.insert(full);
			}
		}
	};

	if let Ok(out) = Command::new("git")
		.args(["status", "--porcelain", "--untracked-files=all", "--"])
		.arg(root_dir)
		.current_dir(&git_root)
		.output()
	{
		if out.status.success() {
			for line in String::from_utf8_lossy(&out.stdout).lines() {
				if line.len() < 4 {
					continue;
				}
				let rest = &line[3..];
				let target_path = rest.split(" -> ").last().unwrap_or(rest);
				push_rel(target_path);
			}
		}
	}

	if let Some(base) = base_ref.filter(|s| !s.trim().is_empty()) {
		if let Ok(out) = Command::new("git")
			.args(["diff", "--name-only", &format!("{base}...HEAD"), "--"])
			.arg(root_dir)
			.current_dir(&git_root)
			.output()
		{
			if out.status.success() {
				for line in String::from_utf8_lossy(&out.stdout).lines() {
					push_rel(line);
				}
			}
		}
	}

	set.into_iter().collect()
}

fn filter_diagnostics_to_changed(
	diagnostics: Vec<TypecheckDiagnostic>,
	changed_files: &[PathBuf],
	work_dir: Option<&Path>,
) -> (Vec<TypecheckDiagnostic>, usize) {
	let allowed: std::collections::HashSet<String> = changed_files
		.iter()
		.map(|p| normalize_diag_path(&p.to_string_lossy(), work_dir).to_ascii_lowercase())
		.collect();
	let before = diagnostics.len();
	let kept: Vec<TypecheckDiagnostic> = diagnostics
		.into_iter()
		.filter(|d| {
			let norm = normalize_diag_path(&d.file, work_dir).to_ascii_lowercase();
			allowed.contains(&norm) || allowed.iter().any(|a| a.ends_with(&norm) || norm.ends_with(a))
		})
		.collect();
	let dropped = before.saturating_sub(kept.len());
	(kept, dropped)
}

fn apply_typecheck_baseline(
	diagnostics: Vec<TypecheckDiagnostic>,
	baseline_path: &Path,
	work_dir: Option<&Path>,
	update: bool,
) -> (Vec<TypecheckDiagnostic>, usize, Option<String>) {
	let key_of = |d: &TypecheckDiagnostic| BaselineKey {
		file: normalize_diag_path(&d.file, work_dir),
		code: d.code.clone(),
		message: d.message.clone(),
	};

	if update {
		let mut entries: Vec<BaselineKey> = diagnostics.iter().map(&key_of).collect();
		entries.sort_by(|a, b| (&a.file, &a.code, &a.message).cmp(&(&b.file, &b.code, &b.message)));
		entries.dedup();
		let count = entries.len();
		let payload = TypecheckBaseline { version: 1, entries };
		if let Some(parent) = baseline_path.parent() {
			let _ = std::fs::create_dir_all(parent);
		}
		match serde_json::to_string_pretty(&payload)
			.ok()
			.and_then(|s| std::fs::write(baseline_path, s + "\n").ok())
		{
			Some(()) => (
				Vec::new(),
				count,
				Some(format!(
					"Updated typecheck baseline at {} ({count} known diagnostic(s))",
					baseline_path.display()
				)),
			),
			None => (
				diagnostics,
				0,
				Some(format!("Failed to write baseline at {}", baseline_path.display())),
			),
		}
	} else {
		let Ok(raw) = std::fs::read_to_string(baseline_path) else {
			return (
				diagnostics,
				0,
				Some(format!(
					"Baseline file {} not found (run with `--update-baseline` to create it)",
					baseline_path.display()
				)),
			);
		};
		let Ok(parsed) = serde_json::from_str::<TypecheckBaseline>(&raw) else {
			return (
				diagnostics,
				0,
				Some(format!("Failed to parse baseline file {}", baseline_path.display())),
			);
		};
		let known: std::collections::HashSet<BaselineKey> = parsed.entries.into_iter().collect();
		let before = diagnostics.len();
		let remaining: Vec<TypecheckDiagnostic> = diagnostics
			.into_iter()
			.filter(|d| !known.contains(&key_of(d)))
			.collect();
		let baselined = before.saturating_sub(remaining.len());
		(remaining, baselined, None)
	}
}

fn run_luau_typecheck_filtered(
	target: Option<&Path>,
	explicit_files: &[PathBuf],
	sourcemap_override: Option<&Path>,
	filter: &TypecheckFilter,
	changed_files: Option<&[PathBuf]>,
) -> TypecheckReport {
	let Some((bin_path, kind)) = find_luau_analyzer() else {
		return TypecheckReport {
			ran: false,
			available: false,
			binary: None,
			error_count: 0,
			warning_count: 0,
			baselined_count: 0,
			filtered_out_count: 0,
			changed_files: Vec::new(),
			diagnostics: Vec::new(),
			message: Some(String::from(
				"Neither `luau-analyze` nor `luau-lsp` found. Run `polaris toolchain install` to auto-install luau-lsp + globalTypes.d.luau into %LOCALAPPDATA%\\Polaris\\bin (or set POLARIS_LUAU_ANALYZE).",
			)),
		};
	};

	let mut work_dir: Option<PathBuf> = None;
	let mut input_paths: Vec<PathBuf> = Vec::new();
	let mut temp_sourcemap: Option<PathBuf> = None;
	let mut sourcemap_path: Option<PathBuf> = sourcemap_override.map(Path::to_path_buf);

	if !explicit_files.is_empty() {
		for f in explicit_files {
			let resolved = f.resolve().unwrap_or_else(|_| f.clone());
			if resolved.exists() {
				input_paths.push(resolved);
			}
		}
		if let Some(first) = input_paths.first() {
			work_dir = first.parent().map(Path::to_path_buf);
		}
	} else if let Some(t) = target {
		let resolved = t.resolve().unwrap_or_else(|_| t.to_path_buf());
		if resolved.is_file()
			&& resolved
				.extension()
				.and_then(|e| e.to_str())
				.is_some_and(|e| e == "luau" || e == "lua")
		{
			work_dir = resolved.parent().map(Path::to_path_buf);
			input_paths.push(resolved);
		} else if let Ok(proj_path) = project::resolve(resolved.clone()) {
			if proj_path.exists() {
				let root_dir = proj_path.get_parent().to_path_buf();
				work_dir = Some(root_dir.clone());
				let src_dir = root_dir.join("src");
				if src_dir.is_dir() {
					collect_luau_files_recursive(&src_dir, &mut input_paths);
				} else {
					collect_luau_files_recursive(&root_dir, &mut input_paths);
				}
				if sourcemap_path.is_none() {
					let existing = root_dir.join("sourcemap.json");
					if existing.is_file() {
						sourcemap_path = Some(existing);
					} else if let Ok(proj) = Project::load(&proj_path) {
						if let Ok(core) = Core::new(proj, false) {
							let tmp = env::temp_dir().join(format!("polaris_sourcemap_{}.json", std::process::id()));
							if core.sourcemap(Some(tmp.clone()), true).is_ok() {
								sourcemap_path = Some(tmp.clone());
								temp_sourcemap = Some(tmp);
							}
						}
					}
				}
			}
		}
	} else if let Ok(proj_path) = project::resolve(PathBuf::new()) {
		if proj_path.exists() {
			let root_dir = proj_path.get_parent().to_path_buf();
			work_dir = Some(root_dir.clone());
			let src_dir = root_dir.join("src");
			if src_dir.is_dir() {
				collect_luau_files_recursive(&src_dir, &mut input_paths);
			} else {
				collect_luau_files_recursive(&root_dir, &mut input_paths);
			}
			if sourcemap_path.is_none() {
				let existing = root_dir.join("sourcemap.json");
				if existing.is_file() {
					sourcemap_path = Some(existing);
				}
			}
		}
	}

	let changed_labels: Vec<String> = changed_files
		.map(|list| {
			list.iter()
				.map(|p| normalize_diag_path(&p.to_string_lossy(), work_dir.as_deref()))
				.collect()
		})
		.unwrap_or_default();

	if let Some(changed) = changed_files {
		if filter.changed_only {
			if changed.is_empty() {
				if let Some(tmp) = temp_sourcemap {
					let _ = std::fs::remove_file(tmp);
				}
				return TypecheckReport {
					ran: true,
					available: true,
					binary: Some(bin_path.to_string_lossy().to_string()),
					error_count: 0,
					warning_count: 0,
					baselined_count: 0,
					filtered_out_count: 0,
					changed_files: Vec::new(),
					diagnostics: Vec::new(),
					message: Some(String::from("No git-changed .luau/.lua files to typecheck")),
				};
			}
			input_paths = changed.to_vec();
		}
	}

	if input_paths.is_empty() {
		if let Some(tmp) = temp_sourcemap {
			let _ = std::fs::remove_file(tmp);
		}
		return TypecheckReport {
			ran: true,
			available: true,
			binary: Some(bin_path.to_string_lossy().to_string()),
			error_count: 0,
			warning_count: 0,
			baselined_count: 0,
			filtered_out_count: 0,
			changed_files: changed_labels,
			diagnostics: Vec::new(),
			message: Some(String::from("No .luau/.lua files found to typecheck")),
		};
	}

	// Locate optional Roblox globalTypes.d.luau definitions
	let defs_path: Option<PathBuf> = work_dir
		.as_ref()
		.map(|d| d.join("globalTypes.d.luau"))
		.filter(|p| p.is_file())
		.or_else(|| {
			directories::BaseDirs::new()
				.map(|b| {
					b.data_local_dir()
						.join("Polaris")
						.join("bin")
						.join("globalTypes.d.luau")
				})
				.filter(|p| p.is_file())
		})
		.or_else(|| {
			directories::BaseDirs::new()
				.map(|b| b.data_local_dir().join("Polaris").join("globalTypes.d.luau"))
				.filter(|p| p.is_file())
		});

	if let Some(ref defs) = defs_path {
		let _ = crate::cli::toolchain::ensure_modern_roblox_types(defs);
	}

	let mut cmd = Command::new(&bin_path);
	if let Some(ref wd) = work_dir {
		cmd.current_dir(wd);
	}

	match kind {
		AnalyzerKind::LuauAnalyze => {
			cmd.arg("--formatter=plain");
			if let Some(ref defs) = defs_path {
				cmd.arg(format!("--definitions={}", defs.display()));
			}
			for f in &input_paths {
				cmd.arg(f);
			}
		}
		AnalyzerKind::LuauLsp => {
			cmd.arg("analyze");
			cmd.arg("--formatter=plain");
			if let Some(ref sm) = sourcemap_path {
				cmd.arg(format!("--sourcemap={}", sm.display()));
			}
			if let Some(ref defs) = defs_path {
				cmd.arg(format!("--definitions={}", defs.display()));
			}
			for f in &input_paths {
				cmd.arg(f);
			}
		}
	}

	let output_res = cmd.output();
	if let Some(tmp) = temp_sourcemap {
		let _ = std::fs::remove_file(tmp);
	}

	match output_res {
		Ok(out) => {
			let mut combined = String::from_utf8_lossy(&out.stdout).to_string();
			let stderr = String::from_utf8_lossy(&out.stderr);
			if !stderr.trim().is_empty() {
				if !combined.is_empty() {
					combined.push('\n');
				}
				combined.push_str(&stderr);
			}
			let mut diagnostics = parse_luau_analyze_output(&combined);
			for d in &mut diagnostics {
				let cleaned = d.file.trim().trim_start_matches('[').trim_end_matches(']');
				let cleaned = cleaned.strip_prefix("game/").unwrap_or(cleaned);
				d.file = normalize_diag_path(cleaned, work_dir.as_deref());
			}
			let mut filtered_out_count = 0usize;
			if let Some(changed) = changed_files {
				if filter.changed_only {
					let (kept, dropped) = filter_diagnostics_to_changed(diagnostics, changed, work_dir.as_deref());
					diagnostics = kept;
					filtered_out_count = dropped;
				}
			}

			let mut baselined_count = 0usize;
			let mut baseline_msg: Option<String> = None;
			let baseline_path = filter.baseline.clone().or_else(|| {
				filter.update_baseline.then(|| {
					work_dir
						.clone()
						.unwrap_or_else(|| env::current_dir().unwrap_or_default())
						.join(".polaris")
						.join("typecheck-baseline.json")
				})
			});
			if let Some(ref bpath) = baseline_path {
				let (remaining, bcount, bmsg) =
					apply_typecheck_baseline(diagnostics, bpath, work_dir.as_deref(), filter.update_baseline);
				diagnostics = remaining;
				baselined_count = bcount;
				baseline_msg = bmsg;
			}

			let error_count = diagnostics.iter().filter(|d| d.severity == "error").count();
			let warning_count = diagnostics.iter().filter(|d| d.severity == "warning").count();
			let message = baseline_msg.or_else(|| {
				if !out.status.success()
					&& diagnostics.is_empty()
					&& filtered_out_count == 0
					&& baselined_count == 0
					&& !combined.trim().is_empty()
				{
					Some(combined.trim().to_owned())
				} else {
					None
				}
			});

			TypecheckReport {
				ran: true,
				available: true,
				binary: Some(bin_path.to_string_lossy().to_string()),
				error_count,
				warning_count,
				baselined_count,
				filtered_out_count,
				changed_files: changed_labels,
				diagnostics,
				message,
			}
		}
		Err(err) => TypecheckReport {
			ran: false,
			available: true,
			binary: Some(bin_path.to_string_lossy().to_string()),
			error_count: 0,
			warning_count: 0,
			baselined_count: 0,
			filtered_out_count: 0,
			changed_files: changed_labels,
			diagnostics: Vec::new(),
			message: Some(format!("Failed to execute typechecker: {err}")),
		},
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn parses_luau_analyze_and_lsp_diagnostics() {
		let sample = "\
src/Server/Main.server.luau(14,7-20): TypeError: Key 'Helth' not found in class 'Humanoid'
src/Shared/Util.luau(42,1): Warning: Unused local variable 'tmp'
C:\\proj\\src\\Client\\HUD.client.luau:8:12: UnknownGlobal: Unknown global 'fooBar'
";
		let diags = parse_luau_analyze_output(sample);
		assert_eq!(diags.len(), 3);
		assert_eq!(diags[0].file, "src/Server/Main.server.luau");
		assert_eq!(diags[0].line, 14);
		assert_eq!(diags[0].column, 7);
		assert_eq!(diags[0].severity, "error");
		assert_eq!(diags[0].code, "TypeError");

		assert_eq!(diags[1].severity, "warning");
		assert_eq!(diags[1].line, 42);

		assert_eq!(diags[2].file, "C:\\proj\\src\\Client\\HUD.client.luau");
		assert_eq!(diags[2].line, 8);
		assert_eq!(diags[2].column, 12);
		assert_eq!(diags[2].severity, "error");

		let lsp_v171 = "Executor.luau:219:20-29: (W0) DeprecatedApi: Function 'getfenv' is deprecated";
		let d2 = parse_luau_analyze_output(lsp_v171);
		assert_eq!(d2.len(), 1);
		assert_eq!(d2[0].line, 219);
		assert_eq!(d2[0].column, 20);
		assert_eq!(d2[0].code, "DeprecatedApi");
		assert_eq!(d2[0].severity, "warning");
	}

	#[test]
	fn filters_typecheck_diagnostics_for_changed_only_and_baseline() {
		let diags = vec![
			TypecheckDiagnostic {
				file: "src/Client/Touched.client.luau".into(),
				line: 10,
				column: 1,
				severity: "error".into(),
				code: "TypeError".into(),
				message: "Type 'string' could not be converted into 'number'".into(),
			},
			TypecheckDiagnostic {
				file: "src/Server/Legacy.server.luau".into(),
				line: 99,
				column: 5,
				severity: "error".into(),
				code: "UnknownGlobal".into(),
				message: "Unknown global 'oldGlobal'".into(),
			},
		];

		let (kept, dropped) =
			filter_diagnostics_to_changed(diags.clone(), &[PathBuf::from("src/Client/Touched.client.luau")], None);
		assert_eq!(kept.len(), 1);
		assert_eq!(dropped, 1);
		assert_eq!(kept[0].file, "src/Client/Touched.client.luau");

		let baseline_file = env::temp_dir().join(format!("polaris_tc_baseline_{}.json", std::process::id()));
		let _ = std::fs::remove_file(&baseline_file);
		let (after_update, bcount, _) = apply_typecheck_baseline(diags.clone(), &baseline_file, None, true);
		assert!(after_update.is_empty());
		assert_eq!(bcount, 2);

		let mut shifted = diags;
		shifted[0].line = 42;
		shifted.push(TypecheckDiagnostic {
			file: "src/Client/Touched.client.luau".into(),
			line: 55,
			column: 2,
			severity: "error".into(),
			code: "TypeError".into(),
			message: "Brand new regression".into(),
		});
		let (remaining, suppressed, _) = apply_typecheck_baseline(shifted, &baseline_file, None, false);
		assert_eq!(suppressed, 2);
		assert_eq!(remaining.len(), 1);
		assert_eq!(remaining[0].message, "Brand new regression");
		let _ = std::fs::remove_file(&baseline_file);
	}
}
