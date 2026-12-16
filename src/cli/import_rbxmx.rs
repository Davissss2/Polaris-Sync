use anyhow::{bail, Result};
use clap::Parser;
use serde_json::{json, Value};
use std::{
	fs,
	path::{Path, PathBuf},
};

use crate::{
	argon_error, argon_info,
	cli::{client_util, exec, push_instance, Cli},
	ext::PathExt,
};

/// Import one `.rbxmx`/`.rbxm` file or an entire folder of `.rbxmx`/`.rbxm` files into Roblox Studio natively
#[derive(Parser)]
pub struct ImportRbxmx {
	/// Input `.rbxmx`/`.rbxm` file or directory containing multiple `.rbxmx`/`.rbxm` files
	#[arg()]
	source: PathBuf,

	/// Target parent path in Studio (e.g. `ReplicatedStorage.AnimationSources`)
	#[arg(short = 'p', long = "parent")]
	parent: String,

	/// Replace existing children with the same name under parent (default: true)
	#[arg(long, default_value_t = true, num_args = 0..=1, default_missing_value = "true")]
	replace: bool,

	/// When `source` is a directory, recursively import `.rbxmx`/`.rbxm` files in subfolders
	#[arg(short = 'r', long)]
	recursive: bool,

	/// Create missing Folder segments along `--parent` automatically if they do not exist yet
	#[arg(long = "no-create-parent")]
	no_create_parent: bool,

	/// Optional name override when importing a single file
	#[arg(short = 'n', long)]
	name: Option<String>,

	/// Project path (for multi-project routing)
	#[arg(long)]
	project: Option<PathBuf>,

	/// Timeout in seconds per imported file (default: 30, max: 300)
	#[arg(short = 't', long, default_value_t = 30)]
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

impl ImportRbxmx {
	pub fn main(self) -> Result<()> {
		let project_path = client_util::resolve_optional_project(self.project);
		let target = client_util::resolve_target(project_path.as_deref(), self.session, self.host, self.port)?;
		let timeout_ms = exec::normalize_exec_timeout_ms(self.timeout);

		let value = run_import_rbxmx(
			&target,
			&self.source,
			&self.parent,
			self.replace,
			self.recursive,
			!self.no_create_parent,
			self.name,
			timeout_ms,
		)?;
		let ok = value.get("ok").and_then(Value::as_bool).unwrap_or(false);

		if Cli::json() {
			println!("{}", serde_json::to_string_pretty(&value)?);
			if !ok {
				std::process::exit(1);
			}
			return Ok(());
		}

		let imported = value["imported"].as_u64().unwrap_or(0);
		let total = value["totalFiles"].as_u64().unwrap_or(0);
		let failed = value["failed"].as_u64().unwrap_or(0);
		if ok {
			argon_info!(
				"Imported {imported}/{total} file(s) -> {}",
				value["parent"].as_str().unwrap_or(&self.parent)
			);
		} else {
			argon_error!(
				"import-rbxmx finished with {failed} failure(s) ({imported}/{total} imported): {}",
				value["errors"]
			);
			std::process::exit(1);
		}

		Ok(())
	}
}

fn is_model_file(path: &Path) -> bool {
	path.extension()
		.and_then(|e| e.to_str())
		.is_some_and(|ext| ext.eq_ignore_ascii_case("rbxmx") || ext.eq_ignore_ascii_case("rbxm"))
}

pub fn collect_rbxmx_files(source: &Path, recursive: bool) -> Result<Vec<PathBuf>> {
	if !source.exists() {
		bail!("Source path does not exist: {}", source.display());
	}
	if source.is_file() {
		if !is_model_file(source) {
			bail!("Unsupported file '{}': expected `.rbxmx` or `.rbxm`", source.display());
		}
		return Ok(vec![source.to_path_buf()]);
	}

	let mut files: Vec<PathBuf> = Vec::new();
	fn walk(dir: &Path, recursive: bool, out: &mut Vec<PathBuf>) -> Result<()> {
		let mut entries: Vec<PathBuf> = fs::read_dir(dir)?.filter_map(|e| e.ok()).map(|e| e.path()).collect();
		entries.sort();
		for p in entries {
			if p.is_file() && is_model_file(&p) {
				out.push(p);
			} else if recursive && p.is_dir() {
				walk(&p, true, out)?;
			}
		}
		Ok(())
	}
	walk(source, recursive, &mut files)?;
	files.sort();
	Ok(files)
}

fn ensure_parent_folder(target: &client_util::TargetSession, parent_path: &str) {
	let quoted = serde_json::to_string(parent_path).unwrap_or_else(|_| String::from("\"\""));
	let script = format!(
		r#"
local cleaned = string.gsub({quoted}, "^game%.", "")
local segs = string.split(cleaned, ".")
if #segs == 0 or segs[1] == "" then
	return false
end
local okSvc, cur = pcall(function() return game:GetService(segs[1]) end)
if not okSvc or not cur then
	cur = game:FindFirstChild(segs[1])
end
if not cur then
	return false
end
for i = 2, #segs do
	local child = cur:FindFirstChild(segs[i])
	if not child then
		local folder = Instance.new("Folder")
		folder.Name = segs[i]
		folder.Parent = cur
		child = folder
	end
	cur = child
end
return true
"#
	);
	let _ = exec::run_exec(target, &script, "edit", 8_000, true, false, false);
}

#[allow(clippy::too_many_arguments)]
pub fn run_import_rbxmx(
	target: &client_util::TargetSession,
	raw_source: &Path,
	parent: &str,
	replace: bool,
	recursive: bool,
	create_parent: bool,
	name_override: Option<String>,
	timeout_ms: u64,
) -> Result<Value> {
	let source = raw_source.resolve()?;
	let files = collect_rbxmx_files(&source, recursive)?;
	if files.is_empty() {
		bail!("No `.rbxmx` or `.rbxm` files found in {}", source.display());
	}

	if create_parent {
		ensure_parent_folder(target, parent);
	}

	let single_file = files.len() == 1;
	let mut items: Vec<Value> = Vec::with_capacity(files.len());
	let mut errors: Vec<String> = Vec::new();
	let mut imported: usize = 0;

	for file in &files {
		let item_name = if single_file { name_override.clone() } else { None };
		let res = push_instance::run_push_instance(target, file.clone(), parent, replace, item_name, timeout_ms)?;
		let ok = res.get("ok").and_then(Value::as_bool).unwrap_or(false);
		if ok {
			imported += 1;
			items.push(json!({
				"file": file.file_name().and_then(|n| n.to_str()).unwrap_or("?"),
				"ok": true,
				"path": res["path"],
				"instanceCount": res["instanceCount"],
				"replaced": res["replaced"],
			}));
		} else {
			let err = res
				.get("error")
				.and_then(Value::as_str)
				.unwrap_or("push-instance failed")
				.to_owned();
			errors.push(format!(
				"{}: {err}",
				file.file_name().and_then(|n| n.to_str()).unwrap_or("?")
			));
			items.push(json!({
				"file": file.file_name().and_then(|n| n.to_str()).unwrap_or("?"),
				"ok": false,
				"errorCode": res["errorCode"],
				"error": err,
			}));
		}
	}

	let failed = files.len().saturating_sub(imported);
	Ok(json!({
		"ok": failed == 0,
		"parent": parent,
		"totalFiles": files.len(),
		"imported": imported,
		"failed": failed,
		"items": items,
		"errors": errors,
	}))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn collects_rbxmx_and_rbxm_files_sorted_with_optional_recursion() {
		let root = std::env::temp_dir().join(format!("polaris_import_rbxmx_test_{}", std::process::id()));
		let _ = fs::remove_dir_all(&root);
		fs::create_dir_all(root.join("sub")).unwrap();
		fs::write(root.join("b_idle.rbxmx"), "<roblox/>").unwrap();
		fs::write(root.join("a_slash.rbxm"), "").unwrap();
		fs::write(root.join("notes.txt"), "ignore").unwrap();
		fs::write(root.join("sub/c_dash.rbxmx"), "<roblox/>").unwrap();

		let flat = collect_rbxmx_files(&root, false).unwrap();
		assert_eq!(flat.len(), 2);
		assert!(flat[0].ends_with("a_slash.rbxm"));
		assert!(flat[1].ends_with("b_idle.rbxmx"));

		let deep = collect_rbxmx_files(&root, true).unwrap();
		assert_eq!(deep.len(), 3);
		assert!(deep[2].ends_with("c_dash.rbxmx"));

		let single = collect_rbxmx_files(&root.join("b_idle.rbxmx"), false).unwrap();
		assert_eq!(single.len(), 1);

		let _ = fs::remove_dir_all(&root);
	}
}
