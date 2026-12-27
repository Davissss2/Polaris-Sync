use anyhow::Result;
use clap::Parser;
use serde_json::{json, Value};
use std::{path::PathBuf, time::Instant};

use crate::{
	argon_error, argon_info,
	cli::{check, client_util, push, resolve_assets, smoke_play, Cli},
};

/// 1-shot verified ship pipeline: offline Luau check -> SHA-256 push (--scripts-only) -> smoke-playtest
#[derive(Parser)]
pub struct Ship {
	/// Project directory or `.project.json` file
	#[arg()]
	project: Option<PathBuf>,

	/// Project path (alias for positional `<PROJECT>`)
	#[arg(long = "project", value_name = "PATH", conflicts_with = "project")]
	project_flag: Option<PathBuf>,

	/// Also run external luau-lsp / luau-analyze typechecker
	#[arg(long)]
	typecheck: bool,

	/// Restrict typecheck / lint-traps to git-changed `.luau` files (ignores untouched legacy debt)
	#[arg(long = "changed-only")]
	changed_only: bool,

	/// Optional git base ref for `--changed-only`
	#[arg(long = "base-ref")]
	base_ref: Option<String>,

	/// Baseline JSON file of known typecheck diagnostics to suppress
	#[arg(long = "baseline")]
	baseline: Option<PathBuf>,

	/// Run roblox-brain static trap detector (enabled by default)
	#[arg(long = "no-lint-traps")]
	no_lint_traps: bool,

	/// Abort ship if `--lint-traps` finds any traps
	#[arg(long = "fail-on-traps")]
	fail_on_traps: bool,

	/// Allow syncing non-script instances (by default ship enforces `--scripts-only` safety)
	#[arg(long = "allow-non-scripts")]
	allow_non_scripts: bool,

	/// Abort ship if any script changed in Studio since the last baseline (default: on)
	#[arg(
		long = "fail-on-remote-drift",
		default_value_t = true,
		num_args = 0..=1,
		default_missing_value = "true",
		require_equals = true
	)]
	fail_on_remote_drift: bool,

	/// Opt out of remote Studio drift protection and overwrite Studio with local disk
	#[arg(long = "force-overwrite")]
	force_overwrite: bool,

	/// Smoke playtest duration in seconds (1..30)
	#[arg(short = 'd', long = "smoke-duration", default_value_t = 3.0)]
	smoke_duration: f64,

	/// Maximum seconds to wait for Studio Playtest server/client bridges to connect
	#[arg(long = "boot-timeout", default_value_t = 30)]
	boot_timeout: u64,

	/// Run client UI audit during smoke playtest (TextFits, overlaps, ScreenOrientation=Sensor)
	#[arg(long = "check-ui")]
	check_ui: bool,

	/// Validate SurfaceAppearance/ImageLabel DecalId -> ImageId in Studio before Play
	#[arg(long = "check-assets")]
	check_assets: bool,

	/// Optional Luau file or inline script to run on Client during smoke playtest
	#[arg(long = "client-probe")]
	client_probe: Option<String>,

	/// Optional Luau file or inline script to run on Server during smoke playtest
	#[arg(long = "server-probe")]
	server_probe: Option<String>,

	/// Optional Core Loop trigger action (Luau file or inline code) during smoke playtest
	#[arg(long = "trigger")]
	trigger: Option<String>,

	/// Context where `--trigger` runs (`client` or `server`)
	#[arg(long = "trigger-mode", default_value = "client")]
	trigger_mode: String,

	/// Seconds to wait after `--trigger` before collecting logs/probes
	#[arg(long = "trigger-wait", default_value_t = 0.5)]
	trigger_wait: f64,

	/// Void Y threshold for smoke playtest
	#[arg(long = "void-y", default_value_t = -50.0, allow_hyphen_values = true)]
	void_y: f64,

	/// Do not fail smoke playtest if LocalPlayer character did not spawn
	#[arg(long)]
	no_require_player: bool,

	/// Skip smoke playtest stage (only run check + SHA-256 push)
	#[arg(long = "skip-smoke")]
	skip_smoke: bool,

	/// SHA-256 verification scope for push: auto, changed, all, or none
	#[arg(long = "verify-scope", default_value = "auto")]
	verify_scope: String,

	/// Timeout in seconds for Studio push acknowledgement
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

#[derive(Debug, Clone)]
pub struct ShipOptions {
	pub project: Option<PathBuf>,
	pub typecheck: bool,
	pub changed_only: bool,
	pub base_ref: Option<String>,
	pub baseline: Option<PathBuf>,
	pub lint_traps: bool,
	pub fail_on_traps: bool,
	pub scripts_only: bool,
	pub fail_on_remote_drift: bool,
	pub force_overwrite: bool,
	pub verify_scope: String,
	pub push_timeout_ms: u64,
	pub smoke_duration: f64,
	pub boot_timeout_sec: u64,
	pub check_ui: bool,
	pub check_assets: bool,
	pub client_probe: Option<String>,
	pub server_probe: Option<String>,
	pub trigger: Option<String>,
	pub trigger_mode: String,
	pub trigger_wait: f64,
	pub void_y: f64,
	pub require_player: bool,
	pub skip_smoke: bool,
}

impl Default for ShipOptions {
	fn default() -> Self {
		Self {
			project: None,
			typecheck: false,
			changed_only: false,
			base_ref: None,
			baseline: None,
			lint_traps: true,
			fail_on_traps: false,
			scripts_only: true,
			fail_on_remote_drift: true,
			force_overwrite: false,
			verify_scope: String::from("auto"),
			push_timeout_ms: 15_000,
			smoke_duration: 3.0,
			boot_timeout_sec: 30,
			check_ui: false,
			check_assets: false,
			client_probe: None,
			server_probe: None,
			trigger: None,
			trigger_mode: String::from("client"),
			trigger_wait: 0.5,
			void_y: -50.0,
			require_player: true,
			skip_smoke: false,
		}
	}
}

impl Ship {
	pub fn main(self) -> Result<()> {
		let raw_project = self.project.or(self.project_flag);
		let project_path = client_util::resolve_optional_project(raw_project.clone());
		let target = client_util::resolve_target(project_path.as_deref(), self.session, self.host, self.port)?;
		let opts = ShipOptions {
			project: project_path.or(raw_project),
			typecheck: self.typecheck,
			changed_only: self.changed_only,
			base_ref: self.base_ref,
			baseline: self.baseline,
			lint_traps: !self.no_lint_traps,
			fail_on_traps: self.fail_on_traps,
			scripts_only: !self.allow_non_scripts,
			fail_on_remote_drift: self.fail_on_remote_drift,
			force_overwrite: self.force_overwrite,
			verify_scope: self.verify_scope,
			push_timeout_ms: self.timeout.saturating_mul(1000).clamp(1000, 120_000),
			smoke_duration: self.smoke_duration,
			boot_timeout_sec: self.boot_timeout,
			check_ui: self.check_ui,
			check_assets: self.check_assets,
			client_probe: self.client_probe,
			server_probe: self.server_probe,
			trigger: self.trigger,
			trigger_mode: self.trigger_mode,
			trigger_wait: self.trigger_wait,
			void_y: self.void_y,
			require_player: !self.no_require_player,
			skip_smoke: self.skip_smoke,
		};

		let value = run_ship(&target, &opts)?;
		let ok = value.get("ok").and_then(Value::as_bool).unwrap_or(false);

		if Cli::json() {
			println!("{}", serde_json::to_string(&value)?);
			if !ok {
				std::process::exit(1);
			}
			return Ok(());
		}

		let verdict = value["verdict"].as_str().unwrap_or(if ok { "PASS" } else { "FAIL" });
		let stage = value["stage"].as_str().unwrap_or("done");
		let ms = value["totalDurationMs"].as_u64().unwrap_or(0);
		if ok {
			argon_info!("polaris ship {verdict} ({ms}ms)");
		} else {
			argon_error!(
				"polaris ship {verdict} at stage '{stage}' ({ms}ms): {}",
				value["failureReasons"]
			);
			std::process::exit(1);
		}

		Ok(())
	}
}

pub fn run_ship(target: &client_util::TargetSession, opts: &ShipOptions) -> Result<Value> {
	let total_started = Instant::now();

	// Stage 1: Offline check (syntax + lint + traps + optional typecheck) — abort before touching Studio
	let check_started = Instant::now();
	let check_filter = check::TypecheckFilter {
		changed_only: opts.changed_only,
		base_ref: opts.base_ref.clone(),
		baseline: opts.baseline.clone(),
		update_baseline: false,
	};
	let check_report = check::run_check_filtered(
		opts.project.clone(),
		None,
		true,
		opts.typecheck,
		None,
		opts.lint_traps,
		opts.fail_on_traps,
		&check_filter,
	)?;
	let check_ms = check_started.elapsed().as_millis() as u64;

	let mut check_summary = serde_json::Map::new();
	check_summary.insert("ok".into(), json!(check_report.ok));
	check_summary.insert("issueCount".into(), json!(check_report.issue_count));
	check_summary.insert("trapCount".into(), json!(check_report.trap_count));
	check_summary.insert("durationMs".into(), json!(check_ms));
	if !check_report.issues.is_empty() {
		check_summary.insert("issues".into(), json!(check_report.issues));
	}
	if !check_report.traps.is_empty() {
		check_summary.insert("traps".into(), json!(check_report.traps));
	}
	if let Some(ref tc) = check_report.typecheck {
		check_summary.insert("typecheck".into(), json!(tc));
	}

	if !check_report.ok {
		let mut reasons = Vec::new();
		if !check_report.issues.is_empty() {
			reasons.push(format!("{} Luau syntax/check error(s)", check_report.issues.len()));
		}
		if let Some(ref tc) = check_report.typecheck {
			if tc.ran && tc.error_count > 0 {
				reasons.push(format!("{} Luau typecheck error(s)", tc.error_count));
			}
		}
		if opts.fail_on_traps && check_report.trap_count > 0 {
			reasons.push(format!("{} roblox-brain trap(s)", check_report.trap_count));
		}
		if reasons.is_empty() {
			reasons.push(String::from("Check failed"));
		}

		return Ok(json!({
			"ok": false,
			"verdict": "FAIL",
			"stage": "check",
			"totalDurationMs": total_started.elapsed().as_millis() as u64,
			"check": Value::Object(check_summary),
			"failureReasons": reasons,
		}));
	}

	// Stage 2: SHA-256 verified push to Studio (--scripts-only by default)
	let push_started = Instant::now();
	let push_val = push::run_push_with_drift(
		target,
		Some(opts.scripts_only),
		true,
		false,
		false,
		opts.fail_on_remote_drift,
		opts.force_overwrite,
		"edit",
		&opts.verify_scope,
		opts.push_timeout_ms,
	)?;
	let push_ms = push_started.elapsed().as_millis() as u64;
	let push_ok = push_val.get("ok").and_then(Value::as_bool).unwrap_or(false);

	let mut push_summary = serde_json::Map::new();
	push_summary.insert("ok".into(), json!(push_ok));
	push_summary.insert("scriptsOnly".into(), json!(opts.scripts_only));
	push_summary.insert("durationMs".into(), json!(push_ms));
	for key in [
		"additions",
		"updates",
		"removals",
		"acknowledged",
		"inSync",
		"checkedScripts",
		"errorCode",
		"error",
		"compileErrors",
		"mismatched",
		"driftedScripts",
	] {
		if let Some(v) = push_val.get(key) {
			let skip = v.is_null() || v.as_array().is_some_and(Vec::is_empty);
			if !skip {
				push_summary.insert(key.into(), v.clone());
			}
		}
	}

	if !push_ok {
		let err = push_val
			.get("error")
			.and_then(Value::as_str)
			.unwrap_or("Push to Studio failed");
		let mut out = serde_json::Map::new();
		out.insert("ok".into(), json!(false));
		out.insert("verdict".into(), json!("FAIL"));
		out.insert("stage".into(), json!("push"));
		if let Some(code) = push_val.get("errorCode").filter(|v| !v.is_null()) {
			out.insert("errorCode".into(), code.clone());
		}
		if let Some(drifted) = push_val
			.get("driftedScripts")
			.filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
		{
			out.insert("driftedScripts".into(), drifted.clone());
		}
		out.insert(
			"totalDurationMs".into(),
			json!(total_started.elapsed().as_millis() as u64),
		);
		out.insert("check".into(), Value::Object(check_summary));
		out.insert("push".into(), Value::Object(push_summary));
		out.insert("failureReasons".into(), json!([err]));
		return Ok(Value::Object(out));
	}

	// Optional pre-Play Studio SurfaceAppearance/ImageLabel DecalId -> ImageId validation
	let mut assets_summary: Option<Value> = None;
	if opts.check_assets {
		let assets_val = resolve_assets::run_resolve_assets(target, None, &[], false, false, 30_000)?;
		let exec_ok =
			assets_val.get("ok").and_then(Value::as_bool).unwrap_or(false) && assets_val.get("error").is_none();
		let decals = assets_val.get("decalCount").and_then(Value::as_u64).unwrap_or(0);
		let mismatches = assets_val.get("mismatchCount").and_then(Value::as_u64).unwrap_or(0);
		let remaining = assets_val
			.get("remainingErrors")
			.and_then(Value::as_u64)
			.unwrap_or(decals + mismatches);
		let assets_clean = exec_ok
			&& assets_val
				.get("clean")
				.and_then(Value::as_bool)
				.unwrap_or(remaining == 0);
		assets_summary = Some(assets_val.clone());
		if !assets_clean {
			let reason = if let Some(err) = assets_val.get("error").and_then(Value::as_str) {
				format!("Studio asset check failed: {err}")
			} else {
				format!(
					"Studio asset check found {decals} DecalId and {mismatches} asset-type mismatch(es) on SurfaceAppearance/ImageLabel (run `polaris resolve-assets --fix` before Play)"
				)
			};
			return Ok(json!({
				"ok": false,
				"verdict": "FAIL",
				"stage": "assets",
				"totalDurationMs": total_started.elapsed().as_millis() as u64,
				"check": Value::Object(check_summary),
				"push": Value::Object(push_summary),
				"assets": assets_val,
				"failureReasons": [reason],
			}));
		}
	}

	// Stage 3: Smoke Playtest (optional skip)
	if opts.skip_smoke {
		let mut out = serde_json::Map::new();
		out.insert("ok".into(), json!(true));
		out.insert("verdict".into(), json!("PASS"));
		out.insert("stage".into(), json!("push"));
		out.insert(
			"totalDurationMs".into(),
			json!(total_started.elapsed().as_millis() as u64),
		);
		out.insert("check".into(), Value::Object(check_summary));
		out.insert("push".into(), Value::Object(push_summary));
		if let Some(a) = assets_summary {
			out.insert("assets".into(), a);
		}
		out.insert("smoke".into(), json!({ "skipped": true }));
		return Ok(Value::Object(out));
	}

	let smoke_opts = smoke_play::SmokePlayOptions {
		duration_sec: opts.smoke_duration,
		void_y: opts.void_y,
		boot_timeout_sec: opts.boot_timeout_sec,
		stop_timeout_sec: 8,
		require_player: opts.require_player,
		client_probe: opts.client_probe.clone(),
		server_probe: opts.server_probe.clone(),
		check_ui: opts.check_ui,
		trigger: opts.trigger.clone(),
		trigger_mode: opts.trigger_mode.clone(),
		trigger_wait_sec: opts.trigger_wait,
	};
	let smoke_val = smoke_play::run_smoke_play(target, &smoke_opts)?;
	let smoke_ok = smoke_val.get("ok").and_then(Value::as_bool).unwrap_or(false);

	let mut out = serde_json::Map::new();
	out.insert("ok".into(), json!(smoke_ok));
	out.insert("verdict".into(), json!(if smoke_ok { "PASS" } else { "FAIL" }));
	out.insert("stage".into(), json!(if smoke_ok { "done" } else { "smoke" }));
	out.insert(
		"totalDurationMs".into(),
		json!(total_started.elapsed().as_millis() as u64),
	);
	out.insert("check".into(), Value::Object(check_summary));
	out.insert("push".into(), Value::Object(push_summary));
	if let Some(a) = assets_summary {
		out.insert("assets".into(), a);
	}
	out.insert("smoke".into(), smoke_val.clone());
	if !smoke_ok {
		if let Some(reasons) = smoke_val.get("failureReasons") {
			out.insert("failureReasons".into(), reasons.clone());
		} else if let Some(err) = smoke_val.get("error") {
			out.insert("failureReasons".into(), json!([err]));
		}
	}

	Ok(Value::Object(out))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn ship_cli_drift_flags_default_on_and_opt_out() {
		let s = Ship::try_parse_from(["ship"]).unwrap();
		assert!(s.fail_on_remote_drift);
		assert!(!s.force_overwrite);

		let s2 = Ship::try_parse_from(["ship", "--fail-on-remote-drift", "games/Test"]).unwrap();
		assert!(s2.fail_on_remote_drift);
		assert_eq!(s2.project.as_deref(), Some(std::path::Path::new("games/Test")));

		let s3 = Ship::try_parse_from(["ship", "--fail-on-remote-drift=false", "games/Test"]).unwrap();
		assert!(!s3.fail_on_remote_drift);

		let s4 = Ship::try_parse_from(["ship", "--force-overwrite"]).unwrap();
		assert!(s4.force_overwrite);
	}
}
