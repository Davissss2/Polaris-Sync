//! Asset & permission auditing for Roblox projects.
//!
//! Scans the project DOM tree (SoundId, MeshId, MeshContent, ColorMap,
//! NormalMap, MetalnessMap, RoughnessMap, TextureId, Image, AnimationId, etc.)
//! plus string literals inside Luau scripts to catch broken, empty, zero,
//! local-only, legacy, placeholder or inaccessible asset references.

use rbx_dom_weak::types::{Ref, Variant};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

use crate::{core::tree::Tree, util};

const ASSET_PROPERTIES: &[&str] = &[
	"SoundId",
	"MeshId",
	"MeshContent",
	"TextureID",
	"TextureId",
	"TextureContent",
	"ColorMap",
	"ColorMapContent",
	"NormalMap",
	"NormalMapContent",
	"MetalnessMap",
	"MetalnessMapContent",
	"RoughnessMap",
	"RoughnessMapContent",
	"Image",
	"ImageContent",
	"HoverImage",
	"PressedImage",
	"CursorIcon",
	"AnimationId",
	"Texture",
	"ShirtTemplate",
	"PantsTemplate",
	"Graphic",
	"Video",
	"SkyboxBk",
	"SkyboxDn",
	"SkyboxFt",
	"SkyboxLf",
	"SkyboxRt",
	"SkyboxUp",
	"MoonTextureId",
	"SunTextureId",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AssetReference {
	pub asset_url: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub asset_id: Option<u64>,
	pub instance_path: String,
	pub class_name: String,
	pub property: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub file: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub line: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AssetIssue {
	pub severity: String,
	pub kind: String,
	pub asset_url: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub asset_id: Option<u64>,
	pub instance_path: String,
	pub property: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub file: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub line: Option<usize>,
	pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedImage {
	pub decal_id: u64,
	pub image_id: u64,
	pub decal_url: String,
	pub image_url: String,
	pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StudioAssetCheck {
	pub asset_id: u64,
	pub ok: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub name: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub asset_type_id: Option<u64>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub preload_status: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub resolved_image_id: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub sound_loaded: Option<bool>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub time_length: Option<f64>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub sound_mute_or_denied: Option<bool>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditReport {
	pub ok: bool,
	pub total_references: usize,
	pub unique_asset_ids: Vec<u64>,
	pub issue_count: usize,
	pub error_count: usize,
	pub warning_count: usize,
	pub issues: Vec<AssetIssue>,
	pub references: Vec<AssetReference>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub studio_checks: Vec<StudioAssetCheck>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub resolved_images: Vec<ResolvedImage>,
}

pub fn audit_tree(tree: &Tree) -> AuditReport {
	let mut references = Vec::new();
	let mut issues = Vec::new();

	walk_tree(tree, tree.root_ref(), "", &mut references, &mut issues);

	let mut unique_ids = BTreeSet::new();
	for reference in &references {
		if let Some(id) = reference.asset_id {
			if id > 0 {
				unique_ids.insert(id);
			}
		}
	}

	finalize_report(references, issues, unique_ids.into_iter().collect(), Vec::new())
}

pub fn finalize_report(
	references: Vec<AssetReference>,
	issues: Vec<AssetIssue>,
	unique_asset_ids: Vec<u64>,
	studio_checks: Vec<StudioAssetCheck>,
) -> AuditReport {
	let error_count = issues.iter().filter(|i| i.severity == "error").count();
	let warning_count = issues.iter().filter(|i| i.severity == "warning").count();

	AuditReport {
		ok: error_count == 0,
		total_references: references.len(),
		unique_asset_ids,
		issue_count: issues.len(),
		error_count,
		warning_count,
		issues,
		references,
		studio_checks,
		resolved_images: Vec::new(),
	}
}

fn walk_tree(tree: &Tree, id: Ref, prefix: &str, references: &mut Vec<AssetReference>, issues: &mut Vec<AssetIssue>) {
	let Some(instance) = tree.get_instance(id) else {
		return;
	};

	let current_path = if prefix.is_empty() {
		instance.name.clone()
	} else {
		format!("{prefix}/{}", instance.name)
	};

	let file = tree
		.get_meta(id)
		.and_then(|meta| meta.source.paths().first().map(|p| p.to_string_lossy().to_string()));

	for (prop, value) in &instance.properties {
		let prop_str = prop.as_str();

		if util::is_script(&instance.class) && prop_str == "Source" {
			if let Variant::String(source) = value {
				scan_script_assets(
					source,
					&current_path,
					&instance.class,
					file.as_deref(),
					references,
					issues,
				);
			}
			continue;
		}

		if ASSET_PROPERTIES.contains(&prop_str) {
			if let Some(raw) = extract_content_string(value) {
				classify_asset(
					&raw,
					&current_path,
					&instance.class,
					prop_str,
					file.as_deref(),
					None,
					references,
					issues,
				);
			}
		}
	}

	for &child_id in instance.children() {
		walk_tree(tree, child_id, &current_path, references, issues);
	}
}

fn extract_content_string(value: &Variant) -> Option<String> {
	match value {
		Variant::String(s) => Some(s.clone()),
		Variant::ContentId(c) => Some(c.as_str().to_owned()),
		Variant::Content(c) => c.as_uri().map(str::to_owned),
		_ => None,
	}
}

fn scan_script_assets(
	source: &str,
	instance_path: &str,
	class_name: &str,
	file: Option<&str>,
	references: &mut Vec<AssetReference>,
	issues: &mut Vec<AssetIssue>,
) {
	for (idx, line_text) in source.lines().enumerate() {
		let line_no = idx + 1;
		for uri in extract_asset_uris_from_line(line_text) {
			classify_asset(
				&uri,
				instance_path,
				class_name,
				"Source",
				file,
				Some(line_no),
				references,
				issues,
			);
		}
	}
}

pub fn extract_asset_uris_from_line(line: &str) -> Vec<String> {
	let prefixes = [
		"rbxassetid://",
		"rbxasset://",
		"rbxtemp://",
		"rbxthumb://",
		"http://www.roblox.com/asset/?id=",
		"https://www.roblox.com/asset/?id=",
	];

	let mut found = Vec::new();
	let mut search_from = 0;

	while search_from < line.len() {
		let next_hit = prefixes
			.iter()
			.filter_map(|p| line[search_from..].find(p).map(|pos| (search_from + pos, *p)))
			.min_by_key(|(pos, _)| *pos);

		let Some((start, _prefix)) = next_hit else {
			break;
		};

		let mut end = start;
		for (offset, ch) in line[start..].char_indices() {
			if ch.is_whitespace() || matches!(ch, '"' | '\'' | '`' | ')' | ']' | '}' | ',' | ';' | '<' | '>') {
				break;
			}
			end = start + offset + ch.len_utf8();
		}

		if end > start {
			found.push(line[start..end].to_owned());
			search_from = end;
		} else {
			search_from = start + 1;
		}
	}

	found
}

#[allow(clippy::too_many_arguments)]
fn classify_asset(
	raw: &str,
	instance_path: &str,
	class_name: &str,
	property: &str,
	file: Option<&str>,
	line: Option<usize>,
	references: &mut Vec<AssetReference>,
	issues: &mut Vec<AssetIssue>,
) {
	let trimmed = raw.trim();
	if trimmed.is_empty() {
		return;
	}

	let parsed_id = parse_asset_id(trimmed);

	references.push(AssetReference {
		asset_url: trimmed.to_owned(),
		asset_id: parsed_id,
		instance_path: instance_path.to_owned(),
		class_name: class_name.to_owned(),
		property: property.to_owned(),
		file: file.map(str::to_owned),
		line,
	});

	if trimmed.starts_with("rbxtemp://") {
		issues.push(AssetIssue {
			severity: String::from("error"),
			kind: String::from("temp_asset"),
			asset_url: trimmed.to_owned(),
			asset_id: None,
			instance_path: instance_path.to_owned(),
			property: property.to_owned(),
			file: file.map(str::to_owned),
			line,
			message: String::from("Temporary rbxtemp:// asset only exists in the current Studio session"),
		});
		return;
	}

	if trimmed.starts_with("rbxasset://") {
		if !trimmed.starts_with("rbxasset://textures/") && !trimmed.starts_with("rbxasset://fonts/") {
			issues.push(AssetIssue {
				severity: String::from("warning"),
				kind: String::from("local_asset"),
				asset_url: trimmed.to_owned(),
				asset_id: None,
				instance_path: instance_path.to_owned(),
				property: property.to_owned(),
				file: file.map(str::to_owned),
				line,
				message: String::from("Local rbxasset:// path will not resolve for other players unless bundled"),
			});
		}
		return;
	}

	if trimmed.starts_with("http://www.roblox.com/asset/?id=")
		|| trimmed.starts_with("https://www.roblox.com/asset/?id=")
	{
		issues.push(AssetIssue {
			severity: String::from("warning"),
			kind: String::from("legacy_url"),
			asset_url: trimmed.to_owned(),
			asset_id: parsed_id,
			instance_path: instance_path.to_owned(),
			property: property.to_owned(),
			file: file.map(str::to_owned),
			line,
			message: String::from("Legacy roblox.com/asset/?id= URL; prefer rbxassetid://<id>"),
		});
	}

	if let Some(rest) = trimmed.strip_prefix("rbxassetid://") {
		if rest.is_empty() || !rest.chars().all(|c| c.is_ascii_digit()) {
			issues.push(AssetIssue {
				severity: String::from("error"),
				kind: String::from("invalid_format"),
				asset_url: trimmed.to_owned(),
				asset_id: None,
				instance_path: instance_path.to_owned(),
				property: property.to_owned(),
				file: file.map(str::to_owned),
				line,
				message: format!("Invalid rbxassetid value '{trimmed}': expected digits only"),
			});
			return;
		}
	}

	if let Some(id) = parsed_id {
		if id == 0 {
			issues.push(AssetIssue {
				severity: String::from("error"),
				kind: String::from("zero_id"),
				asset_url: trimmed.to_owned(),
				asset_id: Some(0),
				instance_path: instance_path.to_owned(),
				property: property.to_owned(),
				file: file.map(str::to_owned),
				line,
				message: String::from("Asset ID is 0 (unset/placeholder)"),
			});
		} else if matches!(id, 1 | 123 | 1234 | 12345 | 123456 | 1234567 | 12345678 | 123456789) {
			issues.push(AssetIssue {
				severity: String::from("warning"),
				kind: String::from("placeholder_id"),
				asset_url: trimmed.to_owned(),
				asset_id: Some(id),
				instance_path: instance_path.to_owned(),
				property: property.to_owned(),
				file: file.map(str::to_owned),
				line,
				message: format!("Asset ID {id} looks like a placeholder"),
			});
		}
	}
}

pub fn parse_asset_id(uri: &str) -> Option<u64> {
	if let Some(rest) = uri.strip_prefix("rbxassetid://") {
		return rest.parse::<u64>().ok();
	}
	if let Some(rest) = uri
		.strip_prefix("http://www.roblox.com/asset/?id=")
		.or_else(|| uri.strip_prefix("https://www.roblox.com/asset/?id="))
	{
		let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
		return digits.parse::<u64>().ok();
	}
	if uri.chars().all(|c| c.is_ascii_digit()) {
		return uri.parse::<u64>().ok();
	}
	None
}

const IMAGE_ONLY_PROPERTIES: &[&str] = &[
	"Image",
	"ImageContent",
	"HoverImage",
	"PressedImage",
	"CursorIcon",
	"ColorMap",
	"ColorMapContent",
	"NormalMap",
	"NormalMapContent",
	"MetalnessMap",
	"MetalnessMapContent",
	"RoughnessMap",
	"RoughnessMapContent",
	"TextureID",
	"TextureId",
	"TextureContent",
	"Texture",
	"SkyboxBk",
	"SkyboxDn",
	"SkyboxFt",
	"SkyboxLf",
	"SkyboxRt",
	"SkyboxUp",
	"MoonTextureId",
	"SunTextureId",
];

pub fn collect_sound_asset_ids(report: &AuditReport) -> Vec<u64> {
	let mut ids = BTreeSet::new();
	for r in &report.references {
		if r.property.eq_ignore_ascii_case("SoundId") || r.class_name.eq_ignore_ascii_case("Sound") {
			if let Some(id) = r.asset_id.filter(|&i| i > 0) {
				ids.insert(id);
			}
		}
	}
	ids.into_iter().collect()
}

pub fn collect_image_asset_ids(report: &AuditReport) -> Vec<u64> {
	let mut ids = BTreeSet::new();
	for r in &report.references {
		let is_img_prop = IMAGE_ONLY_PROPERTIES
			.iter()
			.any(|p| p.eq_ignore_ascii_case(&r.property));
		let is_script = r.property == "Source";
		if is_img_prop || is_script {
			if let Some(id) = r.asset_id.filter(|&i| i > 0) {
				ids.insert(id);
			}
		}
	}
	ids.into_iter().collect()
}

/// Extracts the underlying Image asset ID from a Roblox Decal XML document
/// (e.g. returned by `https://assetdelivery.roblox.com/v1/asset/?id=<decalId>`).
pub fn extract_decal_image_id_from_xml(xml: &str) -> Option<u64> {
	if !xml.contains("class=\"Decal\"") && !xml.contains("class='Decal'") {
		return None;
	}
	for marker in ["rbxassetid://", "roblox.com/asset/?id="] {
		if let Some(idx) = xml.find(marker) {
			let rest = &xml[idx + marker.len()..];
			let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
			if let Ok(id) = digits.parse::<u64>() {
				if id > 0 {
					return Some(id);
				}
			}
		}
	}
	None
}

/// Batch-resolves DecalId -> real ImageId over HTTPS via Roblox AssetDelivery
/// when `--resolve-images` is requested without Studio (or for unresolved IDs).
pub fn resolve_decals_http(asset_ids: &[u64]) -> Vec<ResolvedImage> {
	let Ok(client) = reqwest::blocking::Client::builder()
		.connect_timeout(std::time::Duration::from_secs(3))
		.timeout(std::time::Duration::from_secs(6))
		.build()
	else {
		return Vec::new();
	};

	let mut resolved = Vec::new();
	for &id in asset_ids.iter().take(60) {
		if id == 0 {
			continue;
		}
		let url = format!("https://assetdelivery.roblox.com/v1/asset/?id={id}");
		let Ok(resp) = client.get(&url).send() else {
			continue;
		};
		if !resp.status().is_success() {
			continue;
		}
		let Ok(text) = resp.text() else {
			continue;
		};
		if let Some(img_id) = extract_decal_image_id_from_xml(&text) {
			if img_id != id {
				resolved.push(ResolvedImage {
					decal_id: id,
					image_id: img_id,
					decal_url: format!("rbxassetid://{id}"),
					image_url: format!("rbxassetid://{img_id}"),
					source: String::from("http"),
				});
			}
		}
	}
	resolved
}

/// Builds a self-contained Luau snippet that verifies asset accessibility,
/// preload status, Sound.TimeLength > 0.05 (mute/403 detection), and optional
/// batch DecalId -> ImageId resolution inside the connected Roblox Studio session.
pub fn build_studio_audit_luau(asset_ids: &[u64], sound_ids: &[u64], resolve_images: bool) -> String {
	let id_list = asset_ids.iter().map(u64::to_string).collect::<Vec<_>>().join(", ");
	let sound_set = sound_ids
		.iter()
		.map(|id| format!("[{id}] = true"))
		.collect::<Vec<_>>()
		.join(", ");
	let resolve_flag = if resolve_images { "true" } else { "false" };

	format!(
		r#"
local MarketplaceService = game:GetService("MarketplaceService")
local ContentProvider = game:GetService("ContentProvider")
local SoundService = game:GetService("SoundService")

local ids = {{ {id_list} }}
local knownSoundIds = {{ {sound_set} }}
local resolveImages = {resolve_flag}

local function normalizeAssetUrl(raw)
	if type(raw) ~= "string" or raw == "" then
		return nil
	end
	local digits = string.match(raw, "rbxassetid://(%d+)")
		or string.match(raw, "asset/%?id=(%d+)")
		or string.match(raw, "^(%d+)$")
	if digits then
		return "rbxassetid://" .. digits
	end
	return raw
end

local results = {{}}
local entryById = {{}}
local soundChecks = {{}}

for _, id in ipairs(ids) do
	local entry = {{ assetId = id, ok = true }}
	entryById[id] = entry
	local infoOk, info = pcall(function()
		return MarketplaceService:GetProductInfo(id)
	end)
	if infoOk and type(info) == "table" then
		entry.name = info.Name
		entry.assetTypeId = info.AssetTypeId
	else
		entry.ok = false
		entry.error = tostring(info)
	end

	local preloadStatus = "Unknown"
	pcall(function()
		ContentProvider:PreloadAsync({{ "rbxassetid://" .. tostring(id) }}, function(_assetId, status)
			preloadStatus = status.Name
		end)
	end)
	entry.preloadStatus = preloadStatus
	if preloadStatus == "Failure" then
		entry.ok = false
		entry.error = entry.error or "Asset failed to preload (broken, moderated, or missing permissions)"
	end

	-- Resolve DecalId (AssetTypeId == 13) -> real ImageId when requested or detected
	if resolveImages and (entry.assetTypeId == 13 or entry.assetTypeId == nil) then
		local okObj, objs = pcall(function()
			return game:GetObjects("rbxassetid://" .. tostring(id))
		end)
		if okObj and type(objs) == "table" and objs[1] then
			local decal = if objs[1]:IsA("Decal") then objs[1] else objs[1]:FindFirstChildWhichIsA("Decal", true)
			if decal and decal.Texture and decal.Texture ~= "" then
				local normalized = normalizeAssetUrl(decal.Texture)
				if normalized and normalized ~= ("rbxassetid://" .. tostring(id)) then
					entry.resolvedImageId = normalized
				end
			end
			for _, o in ipairs(objs) do
				pcall(function() o:Destroy() end)
			end
		end
	end

	-- Queue Sound.TimeLength check for SoundId references or Audio assets (AssetTypeId == 3)
	if knownSoundIds[id] or entry.assetTypeId == 3 then
		local snd = Instance.new("Sound")
		snd.Name = "__PolarisAuditSound_" .. tostring(id)
		snd.SoundId = "rbxassetid://" .. tostring(id)
		snd.Volume = 0
		snd.Parent = SoundService
		table.insert(soundChecks, {{ id = id, sound = snd, entry = entry }})
	end

	table.insert(results, entry)
end

-- Batch-preload all temporary Sound instances and wait in one shared deadline loop
if #soundChecks > 0 then
	local instances = {{}}
	for _, sc in ipairs(soundChecks) do
		table.insert(instances, sc.sound)
	end
	pcall(function()
		ContentProvider:PreloadAsync(instances)
	end)
	local deadline = os.clock() + 2.0
	while os.clock() < deadline do
		local pending = false
		for _, sc in ipairs(soundChecks) do
			if not sc.sound.IsLoaded or sc.sound.TimeLength <= 0.05 then
				pending = true
				break
			end
		end
		if not pending then
			break
		end
		task.wait(0.05)
	end
	for _, sc in ipairs(soundChecks) do
		local loaded = sc.sound.IsLoaded
		local tl = math.floor(sc.sound.TimeLength * 1000 + 0.5) / 1000
		sc.entry.soundLoaded = loaded
		sc.entry.timeLength = tl
		if not loaded or tl <= 0.05 then
			sc.entry.ok = false
			sc.entry.soundMuteOrDenied = true
			sc.entry.error = sc.entry.error or ("Sound failed to load or TimeLength <= 0.05s (" .. tostring(tl) .. "s) — mute, 403, or missing universe permission")
		end
		pcall(function() sc.sound:Destroy() end)
	end
end

return results
"#
	)
}

/// Merges resolved Decal -> Image mappings into the audit report and emits actionable issues.
pub fn merge_resolved_images(report: &mut AuditReport, resolved: Vec<ResolvedImage>) {
	let mut ref_by_id: BTreeMap<u64, Vec<&AssetReference>> = BTreeMap::new();
	for reference in &report.references {
		if let Some(id) = reference.asset_id {
			ref_by_id.entry(id).or_default().push(reference);
		}
	}

	let mut existing_decals: BTreeSet<u64> = report.resolved_images.iter().map(|r| r.decal_id).collect();
	let mut new_issues = Vec::new();

	for item in resolved {
		if !existing_decals.insert(item.decal_id) {
			continue;
		}
		if let Some(refs) = ref_by_id.get(&item.decal_id) {
			for reference in refs {
				let is_img_prop = IMAGE_ONLY_PROPERTIES
					.iter()
					.any(|p| p.eq_ignore_ascii_case(&reference.property));
				let severity = if is_img_prop { "error" } else { "warning" };
				new_issues.push(AssetIssue {
					severity: String::from(severity),
					kind: String::from("decal_instead_of_image"),
					asset_url: reference.asset_url.clone(),
					asset_id: Some(item.decal_id),
					instance_path: reference.instance_path.clone(),
					property: reference.property.clone(),
					file: reference.file.clone(),
					line: reference.line,
					message: format!(
						"Asset {} is a Decal, not an Image; replace with {}",
						item.decal_id, item.image_url
					),
				});
			}
		}
		report.resolved_images.push(item);
	}

	report.issues.extend(new_issues);
	report.issue_count = report.issues.len();
	report.error_count = report.issues.iter().filter(|i| i.severity == "error").count();
	report.warning_count = report.issues.iter().filter(|i| i.severity == "warning").count();
	report.ok = report.error_count == 0;
}

/// Merges live Studio check failures (including Sound.TimeLength <= 0.05 and DecalId -> ImageId)
/// back into the audit report issues list.
pub fn merge_studio_checks(report: &mut AuditReport, checks: Vec<StudioAssetCheck>) {
	let mut ref_by_id: BTreeMap<u64, Vec<&AssetReference>> = BTreeMap::new();
	for reference in &report.references {
		if let Some(id) = reference.asset_id {
			ref_by_id.entry(id).or_default().push(reference);
		}
	}

	let mut new_issues = Vec::new();
	let mut resolved_from_studio = Vec::new();

	for check in &checks {
		if let Some(ref resolved_url) = check.resolved_image_id {
			if let Some(img_id) = parse_asset_id(resolved_url) {
				if img_id != check.asset_id {
					resolved_from_studio.push(ResolvedImage {
						decal_id: check.asset_id,
						image_id: img_id,
						decal_url: format!("rbxassetid://{}", check.asset_id),
						image_url: format!("rbxassetid://{img_id}"),
						source: String::from("studio"),
					});
				}
			}
		}

		if !check.ok {
			let kind = if check.sound_mute_or_denied == Some(true) {
				"sound_unplayable"
			} else {
				"studio_inaccessible"
			};
			if let Some(refs) = ref_by_id.get(&check.asset_id) {
				for reference in refs {
					new_issues.push(AssetIssue {
						severity: String::from("error"),
						kind: String::from(kind),
						asset_url: reference.asset_url.clone(),
						asset_id: Some(check.asset_id),
						instance_path: reference.instance_path.clone(),
						property: reference.property.clone(),
						file: reference.file.clone(),
						line: reference.line,
						message: check
							.error
							.clone()
							.unwrap_or_else(|| String::from("Asset is broken, moderated or not accessible in Studio")),
					});
				}
			}
		}
	}

	report.issues.extend(new_issues);
	report.studio_checks = checks;
	report.issue_count = report.issues.len();
	report.error_count = report.issues.iter().filter(|i| i.severity == "error").count();
	report.warning_count = report.issues.iter().filter(|i| i.severity == "warning").count();
	report.ok = report.error_count == 0;

	if !resolved_from_studio.is_empty() {
		merge_resolved_images(report, resolved_from_studio);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn extracts_and_classifies_uris_from_script() {
		let line = r#"local s = "rbxassetid://0"; local t = "rbxtemp://12"; local ok = "rbxassetid://9123456789""#;
		let uris = extract_asset_uris_from_line(line);
		assert_eq!(uris, vec!["rbxassetid://0", "rbxtemp://12", "rbxassetid://9123456789"]);
	}

	#[test]
	fn extracts_image_id_from_decal_xml() {
		let xml = r#"<roblox version="4"><Item class="Decal"><Properties><Content name="Texture"><url>http://www.roblox.com/asset/?id=987654321</url></Content></Properties></Item></roblox>"#;
		assert_eq!(extract_decal_image_id_from_xml(xml), Some(987654321));
		let not_decal = r#"<roblox version="4"><Item class="Part"></Item></roblox>"#;
		assert_eq!(extract_decal_image_id_from_xml(not_decal), None);
	}
}
