--!strict
local AssetService = game:GetService("AssetService")
local CollectionService = game:GetService("CollectionService")
local InsertService = game:GetService("InsertService")
local Lighting = game:GetService("Lighting")
local MarketplaceService = game:GetService("MarketplaceService")
local PhysicsService = game:GetService("PhysicsService")
local Players = game:GetService("Players")
local ReplicatedStorage = game:GetService("ReplicatedStorage")
local RunService = game:GetService("RunService")
local Selection = game:GetService("Selection")
local StarterGui = game:GetService("StarterGui")
local Stats = game:GetService("Stats")

local Polaris = script:FindFirstAncestor("Polaris")
local Dom = require(Polaris.Lib.Dom)
local LogCapture = require(Polaris.LogCapture)
local PlaytestClientRelay = require(Polaris.PlaytestClientRelay)
local recording = require(Polaris.Helpers.recording)

local StudioQuery = {}

-- In-memory caches for fast repeat `resolve-assets` calls
local productInfoCache: { [number]: { ok: boolean, assetTypeId: number?, name: string?, err: string? } } = {}
local decalResolveCache: { [number]: { imageId: number?, imageUrl: string?, checked: boolean } } = {}

local function splitPathSegments(pathStr: string): { string }
	-- Support escaped dots/slashes (`\.` or `\/`) for names like `v1.0` or `HP/MP`
	local segments: { string } = {}
	local buf: { string } = {}
	local i = 1
	local len = #pathStr
	while i <= len do
		local ch = string.sub(pathStr, i, i)
		if ch == "\\" and i < len then
			local nextCh = string.sub(pathStr, i + 1, i + 1)
			if nextCh == "." or nextCh == "/" or nextCh == "\\" then
				table.insert(buf, nextCh)
				i += 2
				continue
			end
		end
		if ch == "." or ch == "/" then
			if #buf > 0 then
				table.insert(segments, table.concat(buf))
				table.clear(buf)
			end
		else
			table.insert(buf, ch)
		end
		i += 1
	end
	if #buf > 0 then
		table.insert(segments, table.concat(buf))
	end
	return segments
end

local function closestChildren(parent: Instance, target: string, limit: number): { string }
	local needle = string.lower(target)
	local exactPrefix: { string } = {}
	local contains: { string } = {}
	local others: { string } = {}

	local kids = if parent == game then {} else parent:GetChildren()
	for _, child in kids do
		local name = child.Name
		local low = string.lower(name)
		local label = `{name} [{child.ClassName}]`
		if string.sub(low, 1, #needle) == needle then
			table.insert(exactPrefix, label)
		elseif string.find(low, needle, 1, true) then
			table.insert(contains, label)
		elseif #others < limit then
			table.insert(others, label)
		end
	end

	local out: { string } = {}
	for _, list in { exactPrefix, contains, others } do
		for _, item in list do
			table.insert(out, item)
			if #out >= limit then
				return out
			end
		end
	end
	return out
end

function StudioQuery.resolvePathDetailed(pathStr: any): (Instance?, string?, { string }?)
	if type(pathStr) == "table" then
		local current: Instance = game
		for idx, seg in pathStr do
			local segment = tostring(seg)
			if idx == 1 and segment == "game" then
				continue
			end
			local nextInst = current:FindFirstChild(segment)
			if not nextInst and current == game then
				local ok, svc = pcall(function()
					return game:GetService(segment)
				end)
				if ok and svc then
					nextInst = svc
				end
			end
			if not nextInst then
				local lastPath = if current == game then "game" else current:GetFullName()
				return nil, lastPath, closestChildren(current, segment, 8)
			end
			current = nextInst
		end
		return current, nil, nil
	end

	if type(pathStr) ~= "string" or pathStr == "" or pathStr == "game" then
		return game, nil, nil
	end

	if pathStr == "@selection" or pathStr == "@selected" then
		local sel = Selection:Get()
		if #sel > 0 then
			return sel[1], nil, nil
		end
		return nil, "Selection", {}
	end

	local cleaned = string.gsub(pathStr, "^game[%.%/]", "")
	if cleaned == "" then
		return game, nil, nil
	end

	local current: Instance = game
	for _, segment in splitPathSegments(cleaned) do
		local nextInst = current:FindFirstChild(segment)
		if not nextInst and current == game then
			local ok, svc = pcall(function()
				return game:GetService(segment)
			end)
			if ok and svc then
				nextInst = svc
			end
		end
		if not nextInst then
			local lastPath = if current == game then "game" else current:GetFullName()
			return nil, lastPath, closestChildren(current, segment, 8)
		end
		current = nextInst
	end
	return current, nil, nil
end

function StudioQuery.resolvePath(pathStr: any): Instance?
	local inst = StudioQuery.resolvePathDetailed(pathStr)
	return inst
end

local function notFoundPayload(pathStr: string, lastValid: string?, suggestions: { string }?): { [string]: any }
	local out: { [string]: any } = {
		ok = false,
		error = if pathStr == "@selection" or pathStr == "@selected"
			then "No instances currently selected in Studio"
			else `Instance not found: {pathStr}`,
	}
	if lastValid and lastValid ~= "" and lastValid ~= "Selection" then
		out.lastValidPath = lastValid
	end
	if suggestions and #suggestions > 0 then
		out.closestChildren = suggestions
	end
	return out
end

local function round2(n: number): number
	return math.floor(n * 100 + 0.5) / 100
end

local function formatColor3(c: Color3): string
	return `rgb({math.floor(c.R * 255 + 0.5)},{math.floor(c.G * 255 + 0.5)},{math.floor(c.B * 255 + 0.5)})`
end

local function formatValue(v: any): any
	local t = typeof(v)
	if t == "nil" or t == "boolean" then
		return v
	elseif t == "number" then
		if v ~= v or v == math.huge or v == -math.huge then
			return tostring(v)
		end
		return round2(v)
	elseif t == "string" then
		if #v > 512 then
			return string.sub(v, 1, 512) .. `... <{#v} bytes>`
		end
		return v
	elseif t == "Vector3" then
		return `{round2(v.X)},{round2(v.Y)},{round2(v.Z)}`
	elseif t == "Vector2" then
		return `{round2(v.X)},{round2(v.Y)}`
	elseif t == "UDim2" then
		return `({round2(v.X.Scale)},{v.X.Offset}),({round2(v.Y.Scale)},{v.Y.Offset})`
	elseif t == "UDim" then
		return `({round2(v.Scale)},{v.Offset})`
	elseif t == "Color3" then
		return formatColor3(v)
	elseif t == "ColorSequence" then
		local parts: { string } = {}
		for _, kp in v.Keypoints do
			table.insert(parts, `{round2(kp.Time)}:{formatColor3(kp.Value)}`)
		end
		return table.concat(parts, " -> ")
	elseif t == "NumberSequence" then
		local parts: { string } = {}
		for _, kp in v.Keypoints do
			if kp.Envelope ~= 0 then
				table.insert(parts, `{round2(kp.Time)}:{round2(kp.Value)}±{round2(kp.Envelope)}`)
			else
				table.insert(parts, `{round2(kp.Time)}:{round2(kp.Value)}`)
			end
		end
		return table.concat(parts, " -> ")
	elseif t == "NumberRange" then
		return `{round2(v.Min)}..{round2(v.Max)}`
	elseif t == "Rect" then
		return `{round2(v.Min.X)},{round2(v.Min.Y)},{round2(v.Max.X)},{round2(v.Max.Y)}`
	elseif t == "Font" then
		local fam = string.match(v.Family, "([^/]+)%.json$") or v.Family
		return `{fam}({v.Weight.Name},{v.Style.Name})`
	elseif t == "CFrame" then
		local p = v.Position
		local rx, ry, rz = v:ToEulerAnglesXYZ()
		return `pos({round2(p.X)},{round2(p.Y)},{round2(p.Z)}) rot({round2(math.deg(rx))},{round2(math.deg(ry))},{round2(math.deg(rz))})`
	elseif t == "Instance" then
		return v:GetFullName()
	elseif t == "EnumItem" then
		return tostring(v)
	else
		return tostring(v)
	end
end

local function matchesClassFilter(inst: Instance, filters: { string }?): boolean
	if not filters or #filters == 0 then
		return true
	end
	for _, cls in filters do
		if inst.ClassName == cls or inst:IsA(cls) then
			return true
		end
	end
	return false
end

local COMMON_ROOT_SERVICES = {
	"Workspace",
	"ReplicatedStorage",
	"ReplicatedFirst",
	"ServerScriptService",
	"ServerStorage",
	"StarterGui",
	"StarterPack",
	"StarterPlayer",
	"Lighting",
	"SoundService",
	"Players",
	"Teams",
}

local function vec3Obj(v: Vector3): { x: number, y: number, z: number }
	return {
		x = round2(v.X),
		y = round2(v.Y),
		z = round2(v.Z),
	}
end

local function attachSpatialBounds(inst: Instance, node: { [string]: any })
	if inst:IsA("BasePart") then
		node.pos = vec3Obj(inst.Position)
		node.size = vec3Obj(inst.Size)
	elseif inst:IsA("Model") then
		local ok, cf, size = pcall(function()
			return inst:GetBoundingBox()
		end)
		if ok and typeof(cf) == "CFrame" and typeof(size) == "Vector3" and size.Magnitude > 0 then
			node.pos = vec3Obj(cf.Position)
			node.size = vec3Obj(size)
		end
	elseif inst:IsA("Attachment") then
		node.pos = vec3Obj(inst.WorldPosition)
	end
end

local function promptPosition(prompt: ProximityPrompt): { x: number, y: number, z: number }?
	local parent = prompt.Parent
	if not parent then
		return nil
	end
	if parent:IsA("Attachment") then
		return vec3Obj(parent.WorldPosition)
	elseif parent:IsA("BasePart") then
		return vec3Obj(parent.Position)
	elseif parent:IsA("Model") then
		local ok, cf = pcall(function()
			return parent:GetBoundingBox()
		end)
		if ok and typeof(cf) == "CFrame" then
			return vec3Obj(cf.Position)
		end
	else
		local ancPart = prompt:FindFirstAncestorWhichIsA("BasePart")
		if ancPart then
			return vec3Obj(ancPart.Position)
		end
	end
	return nil
end

local function collectLightingSummary(): { [string]: any }
	local summary: { [string]: any } = {
		clockTime = round2(Lighting.ClockTime),
		brightness = round2(Lighting.Brightness),
		ambient = formatColor3(Lighting.Ambient),
		outdoorAmbient = formatColor3(Lighting.OutdoorAmbient),
		fogStart = round2(Lighting.FogStart),
		fogEnd = round2(Lighting.FogEnd),
		fogColor = formatColor3(Lighting.FogColor),
		globalShadows = Lighting.GlobalShadows,
		exposureCompensation = round2(Lighting.ExposureCompensation),
	}
	local techOk, tech = pcall(function()
		return (Lighting :: any).Technology
	end)
	if techOk and typeof(tech) == "EnumItem" then
		summary.technology = tech.Name
	end

	local atmo = Lighting:FindFirstChildOfClass("Atmosphere")
	if atmo then
		summary.atmosphere = {
			name = atmo.Name,
			density = round2(atmo.Density),
			offset = round2(atmo.Offset),
			color = formatColor3(atmo.Color),
			decay = formatColor3(atmo.Decay),
			glare = round2(atmo.Glare),
			haze = round2(atmo.Haze),
		}
	end

	local sky = Lighting:FindFirstChildOfClass("Sky")
	if sky then
		summary.sky = {
			name = sky.Name,
			celestialBodiesShown = sky.CelestialBodiesShown,
			starCount = sky.StarCount,
		}
	end

	local bloom = Lighting:FindFirstChildOfClass("BloomEffect")
	if bloom then
		summary.bloom = {
			name = bloom.Name,
			enabled = bloom.Enabled,
			intensity = round2(bloom.Intensity),
			size = round2(bloom.Size),
			threshold = round2(bloom.Threshold),
		}
	end

	local cc = Lighting:FindFirstChildOfClass("ColorCorrectionEffect")
	if cc then
		summary.colorCorrection = {
			name = cc.Name,
			enabled = cc.Enabled,
			brightness = round2(cc.Brightness),
			contrast = round2(cc.Contrast),
			saturation = round2(cc.Saturation),
			tintColor = formatColor3(cc.TintColor),
		}
	end

	local sunRays = Lighting:FindFirstChildOfClass("SunRaysEffect")
	if sunRays then
		summary.sunRays = {
			name = sunRays.Name,
			enabled = sunRays.Enabled,
			intensity = round2(sunRays.Intensity),
			spread = round2(sunRays.Spread),
		}
	end

	return summary
end

function StudioQuery.buildTree(data: any): { [string]: any }
	local pathStr = if type(data.path) == "string" and data.path ~= "" then data.path else "game"
	local root, lastValid, suggestions = StudioQuery.resolvePathDetailed(pathStr)
	if not root then
		return notFoundPayload(pathStr, lastValid, suggestions)
	end

	local maxDepth = math.clamp(tonumber(data.depth) or 2, 0, 6)
	local maxNodes = math.clamp(tonumber(data.maxNodes) or 60, 1, 250)
	local maxChildren = math.clamp(tonumber(data.maxChildren) or 24, 4, 100)
	local classFilter: { string }? = if type(data.classFilter) == "table" and #data.classFilter > 0
		then data.classFilter
		else nil
	local scriptsOnly = data.scriptsOnly == true
	local includeBounds = data.bounds == true

	local visited = 0
	local scanned = 0
	local truncated = false

	local function getChildrenForNode(inst: Instance): { Instance }
		if inst == game then
			local svcs: { Instance } = {}
			for _, name in COMMON_ROOT_SERVICES do
				local ok, svc = pcall(function()
					return game:GetService(name)
				end)
				if ok and svc then
					table.insert(svcs, svc)
				end
			end
			return svcs
		end
		return inst:GetChildren()
	end

	local function walk(inst: Instance, depth: number): any?
		if visited >= maxNodes then
			truncated = true
			return nil
		end

		scanned += 1
		if scanned % 1000 == 0 then
			task.wait()
		end

		local kids = getChildrenForNode(inst)
		local isLeafMatch = (not scriptsOnly or inst:IsA("LuaSourceContainer"))
			and matchesClassFilter(inst, classFilter)

		local childNodes: { any } = {}
		local omittedChildren = 0
		local omittedByClass: { [string]: number } = {}
		if depth < maxDepth then
			local leafFoldMap: { [string]: { [string]: any } } = {}
			for _, child in kids do
				-- Fast leaf fold for identical sibling leaves (name + class) when not expanding deeper
				local isAtMaxDepth = (depth + 1) >= maxDepth
				if not includeBounds and isAtMaxDepth then
					local childLeafMatch = (not scriptsOnly or child:IsA("LuaSourceContainer"))
						and matchesClassFilter(child, classFilter)
					if childLeafMatch then
						local key = child.Name .. "\0" .. child.ClassName
						local existing = leafFoldMap[key]
						if existing then
							existing.repeatCount = (existing.repeatCount or 1) + 1
							continue
						end
					end
				end

				if #childNodes >= maxChildren then
					if not (classFilter or scriptsOnly) or ((not scriptsOnly or child:IsA("LuaSourceContainer")) and matchesClassFilter(child, classFilter)) then
						omittedChildren += 1
						omittedByClass[child.ClassName] = (omittedByClass[child.ClassName] or 0) + 1
					end
					continue
				end

				if visited >= maxNodes then
					truncated = true
					break
				end

				local sub = walk(child, depth + 1)
				if sub then
					table.insert(childNodes, sub)
					if not includeBounds and isAtMaxDepth and sub.children == nil then
						local key = child.Name .. "\0" .. child.ClassName
						leafFoldMap[key] = sub
					end
				end
			end
		end

		if (classFilter or scriptsOnly) and depth > 0 and not isLeafMatch and #childNodes == 0 then
			return nil
		end

		visited += 1
		local node: { [string]: any } = {
			name = inst.Name,
			class = inst.ClassName,
			childCount = #kids,
		}
		if includeBounds then
			attachSpatialBounds(inst, node)
		end
		if #childNodes > 0 then
			node.children = childNodes
		end
		if omittedChildren > 0 then
			node.omittedChildren = omittedChildren
			node.omittedSummary = omittedByClass
		end
		return node
	end

	local tree = walk(root, 0)
	local out: { [string]: any } = {
		ok = true,
		path = if root == game then "game" else root:GetFullName(),
		depth = maxDepth,
		nodeCount = visited,
		truncated = truncated,
		tree = tree,
	}

	if includeBounds then
		local spatialRoot: Instance = if root:IsDescendantOf(workspace) or root == workspace then root else workspace
		local spawnLocations: { any } = {}
		local proximityPrompts: { any } = {}
		local spawnTotal = 0
		local promptTotal = 0
		local descScanned = 0

		for _, desc in spatialRoot:GetDescendants() do
			descScanned += 1
			if descScanned % 2000 == 0 then
				task.wait()
			end
			if desc:IsA("SpawnLocation") then
				spawnTotal += 1
				if #spawnLocations < 16 then
					table.insert(spawnLocations, {
						path = desc:GetFullName(),
						name = desc.Name,
						pos = vec3Obj(desc.Position),
						size = vec3Obj(desc.Size),
						enabled = desc.Enabled,
						neutral = desc.Neutral,
						teamColor = desc.TeamColor.Name,
					})
				end
			elseif desc:IsA("ProximityPrompt") then
				promptTotal += 1
				if #proximityPrompts < 25 then
					local entry: { [string]: any } = {
						path = desc:GetFullName(),
						name = desc.Name,
						actionText = desc.ActionText,
						objectText = desc.ObjectText,
						maxActivationDistance = round2(desc.MaxActivationDistance),
						holdDuration = round2(desc.HoldDuration),
						enabled = desc.Enabled,
					}
					local pos = promptPosition(desc)
					if pos then
						entry.pos = pos
					end
					table.insert(proximityPrompts, entry)
				end
			end
		end

		out.bounds = true
		out.spawnLocations = spawnLocations
		out.spawnLocationsTotal = spawnTotal
		out.proximityPrompts = proximityPrompts
		out.proximityPromptsTotal = promptTotal
		out.lighting = collectLightingSummary()
	end

	return out
end

local function defaultPropertiesFor(inst: Instance): { string }
	local props: { string } = {}
	if inst:IsA("BasePart") then
		props = { "Position", "Size", "Anchored", "CanCollide", "Transparency", "Color", "Material" }
		if inst:IsA("MeshPart") then
			table.insert(props, "MeshId")
			table.insert(props, "TextureID")
		end
	elseif inst:IsA("Model") then
		props = { "PrimaryPart", "WorldPivot" }
	elseif inst:IsA("ScreenGui") then
		props = { "Enabled", "ResetOnSpawn", "DisplayOrder", "IgnoreGuiInset", "ZIndexBehavior" }
	elseif inst:IsA("GuiObject") then
		props = {
			"Position",
			"Size",
			"AnchorPoint",
			"AbsolutePosition",
			"AbsoluteSize",
			"Visible",
			"ZIndex",
			"LayoutOrder",
			"BackgroundColor3",
			"BackgroundTransparency",
		}
		if inst:IsA("TextLabel") or inst:IsA("TextButton") or inst:IsA("TextBox") then
			table.insert(props, "Text")
			table.insert(props, "TextScaled")
			table.insert(props, "TextColor3")
			table.insert(props, "FontFace")
		elseif inst:IsA("ImageLabel") or inst:IsA("ImageButton") then
			table.insert(props, "Image")
			table.insert(props, "ImageColor3")
			table.insert(props, "ScaleType")
		end
	elseif inst:IsA("UIStroke") then
		props = { "Color", "Thickness", "Transparency", "ApplyStrokeMode", "LineJoinMode", "Enabled" }
	elseif inst:IsA("UICorner") then
		props = { "CornerRadius" }
	elseif inst:IsA("UIGradient") then
		props = { "Color", "Transparency", "Rotation", "Offset", "Enabled" }
	elseif inst:IsA("UIListLayout") then
		props = { "FillDirection", "HorizontalAlignment", "VerticalAlignment", "Padding", "SortOrder", "Wraps" }
	elseif inst:IsA("UIGridLayout") then
		props = { "CellSize", "CellPadding", "FillDirection", "HorizontalAlignment", "VerticalAlignment", "SortOrder" }
	elseif inst:IsA("UIPadding") then
		props = { "PaddingTop", "PaddingBottom", "PaddingLeft", "PaddingRight" }
	elseif inst:IsA("Sound") then
		props = { "SoundId", "Volume", "Playing", "Looped", "PlaybackSpeed" }
	elseif inst:IsA("LuaSourceContainer") then
		props = { "Enabled", "RunContext" }
	elseif inst:IsA("SurfaceAppearance") then
		props = { "ColorMap", "NormalMap", "MetalnessMap", "RoughnessMap", "AlphaMode" }
	elseif inst:IsA("ValueBase") then
		props = { "Value" }
	elseif inst:IsA("ParticleEmitter") then
		props = { "Enabled", "Texture", "Color", "Size", "Transparency", "Rate", "Lifetime", "Speed" }
	elseif inst:IsA("Beam") then
		props = { "Enabled", "Texture", "Color", "Transparency", "Width0", "Width1", "Attachment0", "Attachment1" }
	elseif inst:IsA("Light") then
		props = { "Enabled", "Brightness", "Color", "Range" }
	end
	return props
end

local function inspectSingleInstance(inst: Instance, data: any): { [string]: any }
	local propNames: { string } = if type(data.properties) == "table" and #data.properties > 0
		then data.properties
		else defaultPropertiesFor(inst)

	local props: { [string]: any } = {}
	for _, propName in propNames do
		local ok, val = pcall(function()
			return (inst :: any)[propName]
		end)
		if ok then
			props[propName] = formatValue(val)
		end
	end

	-- Include Model bounding box for spatial awareness without polaris_exec
	if inst:IsA("Model") then
		local okBox, cf, size = pcall(function()
			return inst:GetBoundingBox()
		end)
		if okBox and cf and size then
			local p = cf.Position
			props.WorldBounds = `size({round2(size.X)},{round2(size.Y)},{round2(size.Z)}) center({round2(p.X)},{round2(p.Y)},{round2(p.Z)})`
		end
	end

	local attrsRaw = inst:GetAttributes()
	local attrs: { [string]: any } = {}
	local hasAttrs = false
	for k, v in pairs(attrsRaw) do
		attrs[k] = formatValue(v)
		hasAttrs = true
	end

	local tags = CollectionService:GetTags(inst)
	local kids = inst:GetChildren()

	local result: { [string]: any } = {
		ok = true,
		name = inst.Name,
		className = inst.ClassName,
		fullName = if inst == game then "game" else inst:GetFullName(),
		childCount = #kids,
		properties = props,
	}

	if hasAttrs then
		result.attributes = attrs
	end
	if #tags > 0 then
		result.tags = tags
	end
	if data.includeChildren == true and #kids > 0 then
		local childList: { string } = {}
		local limit = math.min(#kids, 40)
		for i = 1, limit do
			table.insert(childList, `{kids[i].Name} [{kids[i].ClassName}]`)
		end
		result.children = childList
		if #kids > limit then
			result.childrenTruncated = #kids - limit
		end
	end

	if inst:IsA("LuaSourceContainer") then
		local readOk, sourceVal = Dom.readProperty(inst, "Source")
		if readOk and type(sourceVal) == "string" then
			local lines = string.split(sourceVal, "\n")
			result.lineCount = #lines
			local around = tonumber(data.aroundLine)
			if data.includeSource == true or around ~= nil then
				local s: number
				local e: number
				if around ~= nil then
					local ctx = math.clamp(tonumber(data.contextLines) or 15, 1, 100)
					s = math.clamp(math.floor(around) - ctx, 1, #lines)
					e = math.clamp(math.floor(around) + ctx, s, #lines)
				else
					s = math.max(1, tonumber(data.startLine) or 1)
					local maxEnd = math.min(#lines, s + 199)
					e = math.clamp(tonumber(data.endLine) or maxEnd, s, math.min(#lines, s + 399))
				end
				local slice: { string } = {}
				for i = s, e do
					table.insert(slice, lines[i])
				end
				result.startLine = s
				result.endLine = e
				result.truncated = s > 1 or e < #lines
				result.source = table.concat(slice, "\n")
			end
		end
	end

	return result
end

function StudioQuery.inspect(data: any): { [string]: any }
	-- Batch mode: `paths: [...]` or `path == "@selection"` with multiple selected instances
	local batchPaths: { string }? = if type(data.paths) == "table" and #data.paths > 0 then data.paths else nil
	local singlePath = tostring(data.path or "")

	if batchPaths or singlePath == "@selection" or singlePath == "@selected" then
		local items: { any } = {}
		local failed = 0

		local targets = batchPaths or { singlePath }
		for _, p in targets do
			local pStr = tostring(p)
			if pStr == "@selection" or pStr == "@selected" then
				local sel = Selection:Get()
				if #sel == 0 then
					failed += 1
					table.insert(items, notFoundPayload(pStr, "Selection", {}))
				else
					local limit = math.min(#sel, 25)
					for i = 1, limit do
						table.insert(items, inspectSingleInstance(sel[i], data))
					end
				end
			else
				local inst, lastValid, suggestions = StudioQuery.resolvePathDetailed(pStr)
				if not inst then
					failed += 1
					table.insert(items, notFoundPayload(pStr, lastValid, suggestions))
				else
					table.insert(items, inspectSingleInstance(inst, data))
				end
			end
		end

		if not batchPaths and #items == 1 then
			return items[1]
		end

		return {
			ok = failed == 0,
			count = #items,
			failed = failed,
			items = items,
		}
	end

	local inst, lastValid, suggestions = StudioQuery.resolvePathDetailed(singlePath)
	if not inst then
		return notFoundPayload(singlePath, lastValid, suggestions)
	end

	return inspectSingleInstance(inst, data)
end

function StudioQuery.search(data: any): { [string]: any }
	local pathStr = if type(data.path) == "string" and data.path ~= "" then data.path else "game"
	local root, lastValid, suggestions = StudioQuery.resolvePathDetailed(pathStr)
	if not root then
		return notFoundPayload(pathStr, lastValid, suggestions)
	end

	local rawQuery = if type(data.query) == "string" and data.query ~= "" then data.query else nil
	local caseSensitive = data.caseSensitive == true
	local needle = if rawQuery then (if caseSensitive then rawQuery else string.lower(rawQuery)) else nil
	local classFilter: { string }? = if type(data.classFilter) == "table" and #data.classFilter > 0
		then data.classFilter
		else nil
	local tagFilter = if type(data.tag) == "string" and data.tag ~= "" then data.tag else nil
	local inSource = data.inSource == true
	local maxResults = math.clamp(tonumber(data.maxResults) or 30, 1, 150)

	local matches: { any } = {}
	local truncated = false
	local scanned = 0

	local function inspectCandidate(inst: Instance): boolean
		scanned += 1
		if scanned % 1200 == 0 then
			task.wait()
		end

		if classFilter and not matchesClassFilter(inst, classFilter) then
			return false
		end
		if tagFilter and not CollectionService:HasTag(inst, tagFilter) then
			return false
		end

		if inSource then
			if not inst:IsA("LuaSourceContainer") then
				return false
			end
			if not needle then
				return false
			end
			local readOk, sourceVal = Dom.readProperty(inst, "Source")
			if not readOk or type(sourceVal) ~= "string" then
				return false
			end
			local hay = if caseSensitive then sourceVal else string.lower(sourceVal)
			if not string.find(hay, needle, 1, true) then
				return false
			end
			local lines = string.split(sourceVal, "\n")
			local lineHits: { any } = {}
			for lineNo, lineText in lines do
				local cmp = if caseSensitive then lineText else string.lower(lineText)
				if string.find(cmp, needle, 1, true) then
					local trimmed = string.match(lineText, "^%s*(.-)%s*$") or lineText
					if #trimmed > 160 then
						trimmed = string.sub(trimmed, 1, 160) .. "..."
					end
					table.insert(lineHits, { line = lineNo, text = trimmed })
					if #lineHits >= 5 then
						break
					end
				end
			end
			table.insert(matches, {
				path = inst:GetFullName(),
				class = inst.ClassName,
				hits = lineHits,
			})
		else
			if needle then
				local hay = if caseSensitive then inst.Name else string.lower(inst.Name)
				if not string.find(hay, needle, 1, true) then
					return false
				end
			end
			table.insert(matches, {
				path = inst:GetFullName(),
				class = inst.ClassName,
			})
		end

		if #matches >= maxResults then
			truncated = true
			return true
		end
		return false
	end

	-- Fast-path: O(tagged) via CollectionService instead of scanning the entire DataModel
	if tagFilter then
		for _, inst in CollectionService:GetTagged(tagFilter) do
			if root == game or inst == root or inst:IsDescendantOf(root) then
				if inspectCandidate(inst) then
					break
				end
			end
		end
	else
		-- Iterative DFS with early exit so we never copy 50k descendants up front
		local stack: { Instance } = {}
		if root == game then
			for i = #COMMON_ROOT_SERVICES, 1, -1 do
				local ok, svc = pcall(function()
					return game:GetService(COMMON_ROOT_SERVICES[i])
				end)
				if ok and svc then
					table.insert(stack, svc)
				end
			end
		else
			table.insert(stack, root)
		end

		while #stack > 0 do
			local inst = table.remove(stack) :: Instance
			if inspectCandidate(inst) then
				break
			end
			local kids = inst:GetChildren()
			for i = #kids, 1, -1 do
				table.insert(stack, kids[i])
			end
		end
	end

	return {
		ok = true,
		root = if root == game then "game" else root:GetFullName(),
		count = #matches,
		truncated = truncated,
		matches = matches,
	}
end

local function parseNumbers(raw: any): { number }?
	if type(raw) == "table" then
		if #raw > 0 then
			local nums: { number } = {}
			for i = 1, #raw do
				local n = tonumber(raw[i])
				if not n then
					return nil
				end
				nums[i] = n
			end
			return nums
		end
	elseif type(raw) == "string" then
		local nums: { number } = {}
		for tok in string.gmatch(raw, "[-+]?%d*%.?%d+") do
			local n = tonumber(tok)
			if n then
				table.insert(nums, n)
			end
		end
		if #nums > 0 then
			return nums
		end
	end
	return nil
end

local function parseColor3(incoming: any): Color3?
	if typeof(incoming) == "Color3" then
		return incoming
	end
	if type(incoming) == "string" then
		local hex = string.match(incoming, "^#?(%x%x%x%x%x%x)$")
		if hex then
			return Color3.fromHex(hex)
		end
	end
	local nums = parseNumbers(incoming)
	if nums and #nums >= 3 then
		if nums[1] > 1 or nums[2] > 1 or nums[3] > 1 then
			return Color3.fromRGB(nums[1], nums[2], nums[3])
		end
		return Color3.new(nums[1], nums[2], nums[3])
	end
	return nil
end

local function parseColorSequence(incoming: any): (boolean, any)
	local single = parseColor3(incoming)
	if single then
		return true, ColorSequence.new(single)
	end
	if type(incoming) == "table" and #incoming > 0 then
		local kps: { ColorSequenceKeypoint } = {}
		local first = incoming[1]
		if type(first) == "table" and (first.time ~= nil or first.t ~= nil) then
			for _, item in incoming do
				local t = math.clamp(tonumber(item.time or item.t) or 0, 0, 1)
				local c = parseColor3(item.color or item.c or item.value)
				if not c then
					return false, "Invalid ColorSequence keypoint color"
				end
				table.insert(kps, ColorSequenceKeypoint.new(t, c))
			end
		else
			local n = #incoming
			for idx, rawCol in incoming do
				local c = parseColor3(rawCol)
				if not c then
					return false, `Invalid ColorSequence color at index {idx}`
				end
				local t = if n == 1 then 0 else (idx - 1) / (n - 1)
				table.insert(kps, ColorSequenceKeypoint.new(t, c))
			end
		end
		table.sort(kps, function(a, b)
			return a.Time < b.Time
		end)
		if #kps == 1 then
			return true, ColorSequence.new(kps[1].Value)
		end
		if kps[1].Time > 0 then
			table.insert(kps, 1, ColorSequenceKeypoint.new(0, kps[1].Value))
		end
		if kps[#kps].Time < 1 then
			table.insert(kps, ColorSequenceKeypoint.new(1, kps[#kps].Value))
		end
		return true, ColorSequence.new(kps)
	end
	return false, "Expected ColorSequence as '#RRGGBB', ['#RRGGBB',...], or [{time,color},...]"
end

local function parseNumberSequence(incoming: any): (boolean, any)
	if type(incoming) == "number" then
		return true, NumberSequence.new(incoming)
	end
	if type(incoming) == "string" then
		local nums = parseNumbers(incoming)
		if nums and #nums == 1 then
			return true, NumberSequence.new(nums[1])
		elseif nums and #nums >= 2 then
			local kps: { NumberSequenceKeypoint } = {}
			for idx, v in nums do
				table.insert(kps, NumberSequenceKeypoint.new((idx - 1) / (#nums - 1), v))
			end
			return true, NumberSequence.new(kps)
		end
	elseif type(incoming) == "table" and #incoming > 0 then
		local kps: { NumberSequenceKeypoint } = {}
		local first = incoming[1]
		if type(first) == "table" and (first.time ~= nil or first.t ~= nil) then
			for _, item in incoming do
				local t = math.clamp(tonumber(item.time or item.t) or 0, 0, 1)
				local v = tonumber(item.value or item.v)
				local env = tonumber(item.envelope or item.e) or 0
				if not v then
					return false, "Invalid NumberSequence keypoint value"
				end
				table.insert(kps, NumberSequenceKeypoint.new(t, v, env))
			end
		else
			local n = #incoming
			for idx, rawVal in incoming do
				local v = tonumber(rawVal)
				if not v then
					return false, `Invalid NumberSequence value at index {idx}`
				end
				local t = if n == 1 then 0 else (idx - 1) / (n - 1)
				table.insert(kps, NumberSequenceKeypoint.new(t, v))
			end
		end
		table.sort(kps, function(a, b)
			return a.Time < b.Time
		end)
		if #kps == 1 then
			return true, NumberSequence.new(kps[1].Value)
		end
		if kps[1].Time > 0 then
			table.insert(kps, 1, NumberSequenceKeypoint.new(0, kps[1].Value, kps[1].Envelope))
		end
		if kps[#kps].Time < 1 then
			table.insert(kps, NumberSequenceKeypoint.new(1, kps[#kps].Value, kps[#kps].Envelope))
		end
		return true, NumberSequence.new(kps)
	end
	return false, "Expected NumberSequence as number, [v0,v1,...], or [{time,value,envelope?},...]"
end

local function parseFont(incoming: any): (boolean, any)
	if type(incoming) == "string" then
		local short = string.match(incoming, "[^%.]+$") or incoming
		local okEnum, fontEnum = pcall(function()
			return (Enum.Font :: any)[short]
		end)
		if okEnum and fontEnum then
			return true, Font.fromEnum(fontEnum)
		end
		if string.find(incoming, "rbxasset://", 1, true) then
			return true, Font.new(incoming)
		end
		local okName, f = pcall(Font.fromName, incoming)
		if okName and f then
			return true, f
		end
		return false, `Unknown Font '{incoming}'`
	elseif type(incoming) == "table" then
		local family = tostring(incoming.family or incoming.name or "FredokaOne")
		local weightName = tostring(incoming.weight or "Regular")
		local styleName = tostring(incoming.style or "Normal")
		local weight = (Enum.FontWeight :: any)[weightName] or Enum.FontWeight.Regular
		local style = (Enum.FontStyle :: any)[styleName] or Enum.FontStyle.Normal
		if string.find(family, "rbxasset://", 1, true) then
			return true, Font.new(family, weight, style)
		end
		local okName, f = pcall(Font.fromName, family, weight, style)
		if okName and f then
			return true, f
		end
		local okEnum, fe = pcall(function()
			return (Enum.Font :: any)[family]
		end)
		if okEnum and fe then
			return true, Font.fromEnum(fe)
		end
		return false, `Unknown Font family '{family}'`
	end
	return false, "Expected Font as 'FredokaOne' or {family, weight?, style?}"
end

local function coercePropertyValue(current: any, incoming: any): (boolean, any)
	local targetType = typeof(current)
	if targetType == "nil" then
		-- Nullable Instance properties (PrimaryPart, Adornee, Attachment0, Part0, etc.)
		if incoming == nil or incoming == "" or incoming == "__NIL__" then
			return true, nil
		end
		if type(incoming) == "string" then
			local resolved = StudioQuery.resolvePath(incoming)
			if resolved then
				return true, resolved
			end
		end
		return true, incoming
	elseif targetType == "boolean" then
		return true, incoming == true or incoming == "true"
	elseif targetType == "number" then
		local n = tonumber(incoming)
		if n == nil then
			return false, `Expected number, got {typeof(incoming)}`
		end
		return true, n
	elseif targetType == "string" then
		return true, tostring(incoming)
	elseif targetType == "Vector3" then
		if type(incoming) == "table" and incoming.X ~= nil then
			return true, Vector3.new(tonumber(incoming.X) or 0, tonumber(incoming.Y) or 0, tonumber(incoming.Z) or 0)
		end
		local nums = parseNumbers(incoming)
		if nums and #nums >= 3 then
			return true, Vector3.new(nums[1], nums[2], nums[3])
		end
		return false, "Expected Vector3 as [x,y,z] or 'x,y,z'"
	elseif targetType == "Vector2" then
		local nums = parseNumbers(incoming)
		if nums and #nums >= 2 then
			return true, Vector2.new(nums[1], nums[2])
		end
		return false, "Expected Vector2 as [x,y] or 'x,y'"
	elseif targetType == "UDim" then
		local nums = parseNumbers(incoming)
		if nums and #nums >= 2 then
			return true, UDim.new(nums[1], nums[2])
		end
		return false, "Expected UDim as [scale,offset]"
	elseif targetType == "UDim2" then
		local nums = parseNumbers(incoming)
		if nums and #nums >= 4 then
			return true, UDim2.new(nums[1], nums[2], nums[3], nums[4])
		end
		return false, "Expected UDim2 as [xs,xo,ys,yo]"
	elseif targetType == "Color3" then
		local col = parseColor3(incoming)
		if col then
			return true, col
		end
		return false, "Expected Color3 as '#RRGGBB', 'rgb(r,g,b)', or [r,g,b]"
	elseif targetType == "ColorSequence" then
		return parseColorSequence(incoming)
	elseif targetType == "NumberSequence" then
		return parseNumberSequence(incoming)
	elseif targetType == "NumberRange" then
		if type(incoming) == "number" then
			return true, NumberRange.new(incoming)
		end
		local nums = parseNumbers(incoming)
		if nums and #nums >= 2 then
			return true, NumberRange.new(nums[1], nums[2])
		elseif nums and #nums == 1 then
			return true, NumberRange.new(nums[1])
		end
		return false, "Expected NumberRange as number or [min,max]"
	elseif targetType == "Rect" then
		local nums = parseNumbers(incoming)
		if nums and #nums >= 4 then
			return true, Rect.new(nums[1], nums[2], nums[3], nums[4])
		end
		return false, "Expected Rect as [x0,y0,x1,y1]"
	elseif targetType == "Font" then
		return parseFont(incoming)
	elseif targetType == "CFrame" then
		local nums = parseNumbers(incoming)
		if nums and #nums >= 6 then
			return true,
				CFrame.new(nums[1], nums[2], nums[3])
					* CFrame.Angles(math.rad(nums[4]), math.rad(nums[5]), math.rad(nums[6]))
		elseif nums and #nums >= 3 then
			return true, CFrame.new(nums[1], nums[2], nums[3])
		end
		return false, "Expected CFrame as [x,y,z] or [x,y,z,rxDeg,ryDeg,rzDeg]"
	elseif targetType == "BrickColor" then
		return true, BrickColor.new(tostring(incoming))
	elseif targetType == "EnumItem" then
		local enumType = (current :: EnumItem).EnumType
		local rawStr = tostring(incoming)
		local shortName = string.match(rawStr, "[^%.]+$") or rawStr
		local ok, item = pcall(function()
			return (enumType :: any)[shortName]
		end)
		if ok and item then
			return true, item
		end
		return false, `Invalid {tostring(enumType)} value '{rawStr}'`
	elseif targetType == "Instance" then
		if incoming == nil or incoming == "" or incoming == "__NIL__" then
			return true, nil
		end
		local resolved = StudioQuery.resolvePath(tostring(incoming))
		if resolved then
			return true, resolved
		end
		return false, `Referenced instance not found: {tostring(incoming)}`
	else
		return true, incoming
	end
end

local function applyMutationsToInstance(
	inst: Instance,
	spec: any,
	updatedProps: { string },
	updatedAttrs: { string },
	tagsAdded: { string },
	tagsRemoved: { string },
	errors: { string }
)
	if type(spec.properties) == "table" then
		for propName, rawVal in pairs(spec.properties) do
			local readOk, current = pcall(function()
				return (inst :: any)[propName]
			end)
			if not readOk then
				table.insert(errors, `Unknown/unreadable property '{propName}'`)
				continue
			end
			local coerceOk, coerced = coercePropertyValue(current, rawVal)
			if not coerceOk then
				table.insert(errors, `{propName}: {tostring(coerced)}`)
				continue
			end
			local writeOk, writeErr = pcall(function()
				(inst :: any)[propName] = coerced
			end)
			if writeOk then
				table.insert(updatedProps, propName)
			else
				table.insert(errors, `{propName}: {tostring(writeErr)}`)
			end
		end
	end

	if type(spec.attributes) == "table" then
		for attrName, rawVal in pairs(spec.attributes) do
			local valToSet = if rawVal == "__NIL__" then nil else rawVal
			local okAttr, errAttr = pcall(function()
				inst:SetAttribute(attrName, valToSet)
			end)
			if okAttr then
				table.insert(updatedAttrs, attrName)
			else
				table.insert(errors, `attr {attrName}: {tostring(errAttr)}`)
			end
		end
	end

	if type(spec.tagsAdd) == "table" then
		for _, tag in spec.tagsAdd do
			if type(tag) == "string" and tag ~= "" then
				CollectionService:AddTag(inst, tag)
				table.insert(tagsAdded, tag)
			end
		end
	end

	if type(spec.tagsRemove) == "table" then
		for _, tag in spec.tagsRemove do
			if type(tag) == "string" and tag ~= "" then
				CollectionService:RemoveTag(inst, tag)
				table.insert(tagsRemoved, tag)
			end
		end
	end
end

local function createSubtree(spec: any, parentInst: Instance, errs: { string }): (Instance?, number)
	local className = tostring(spec.className or "")
	if className == "" then
		table.insert(errs, "Missing className")
		return nil, 0
	end
	local okNew, created = pcall(Instance.new, className)
	if not okNew or not created then
		table.insert(errs, `Cannot create class '{className}': {tostring(created)}`)
		return nil, 0
	end
	if type(spec.name) == "string" and spec.name ~= "" then
		created.Name = spec.name
	end
	local uProps: { string } = {}
	local uAttrs: { string } = {}
	local tAdd: { string } = {}
	local tRem: { string } = {}
	applyMutationsToInstance(created, spec, uProps, uAttrs, tAdd, tRem, errs)

	local totalCreated = 1
	if type(spec.children) == "table" then
		for _, childSpec in spec.children do
			local _, subCount = createSubtree(childSpec, created, errs)
			totalCreated += subCount
		end
	end

	created.Parent = parentInst
	return created, totalCreated
end

local function focusCameraOn(inst: Instance, cframeSpec: any?): (boolean, string?)
	local cam = workspace.CurrentCamera
	if not cam then
		return false, "workspace.CurrentCamera is nil"
	end
	if cframeSpec ~= nil then
		local okC, cf = coercePropertyValue(CFrame.new(), cframeSpec)
		if not okC then
			return false, tostring(cf)
		end
		cam.CFrame = cf
		return true, nil
	end

	local center: Vector3? = nil
	local radius = 12
	if inst:IsA("BasePart") then
		center = inst.Position
		radius = math.max(inst.Size.Magnitude * 0.9, 6)
	elseif inst:IsA("Model") then
		local okBox, cf, size = pcall(function()
			return inst:GetBoundingBox()
		end)
		if okBox and cf and size then
			center = cf.Position
			radius = math.max(size.Magnitude * 0.85, 8)
		end
	elseif inst:IsA("Attachment") then
		center = inst.WorldPosition
		radius = 8
	end

	if not center then
		return false, `Cannot compute 3D bounds for {inst.ClassName}`
	end
	local offset = Vector3.new(radius * 0.8, radius * 0.55, radius * 0.8)
	cam.Focus = CFrame.new(center)
	cam.CFrame = CFrame.lookAt(center + offset, center)
	return true, nil
end

function StudioQuery.setProps(data: any, isEditMode: boolean): { [string]: any }
	-- Batch mutation mode: ops = [{ op: "set"|"create"|"delete"|"clone"|"reparent"|"select"|"focus", ... }]
	if type(data.ops) == "table" and #data.ops > 0 then
		local opResults: { any } = {}
		local failedCount = 0

		local function runBatch()
			for idx, spec in data.ops do
				local op = string.lower(tostring(spec.op or "set"))
				local errs: { string } = {}
				local uProps: { string } = {}
				local uAttrs: { string } = {}
				local tAdd: { string } = {}
				local tRem: { string } = {}

				if op == "create" then
					local parentPath = tostring(spec.parent or spec.path or "")
					local parentInst, lastValid, suggestions = StudioQuery.resolvePathDetailed(parentPath)
					if not parentInst or parentInst == game then
						table.insert(errs, `Parent not found: {parentPath}`)
						local item: { [string]: any } = { index = idx, op = "create", ok = false, errors = errs }
						if lastValid then
							item.lastValidPath = lastValid
						end
						if suggestions and #suggestions > 0 then
							item.closestChildren = suggestions
						end
						failedCount += 1
						table.insert(opResults, item)
					else
						local created, totalCreated = createSubtree(spec, parentInst, errs)
						if created then
							local item: { [string]: any } = {
								index = idx,
								op = "create",
								ok = #errs == 0,
								path = created:GetFullName(),
							}
							if totalCreated > 1 then
								item.createdCount = totalCreated
							end
							if #errs > 0 then
								item.errors = errs
								failedCount += 1
							end
							table.insert(opResults, item)
						else
							failedCount += 1
							table.insert(opResults, { index = idx, op = "create", ok = false, errors = errs })
						end
					end
				elseif op == "delete" then
					local pathStr = tostring(spec.path or "")
					local inst = StudioQuery.resolvePath(pathStr)
					if not inst or inst == game or inst.Parent == game then
						failedCount += 1
						table.insert(opResults, {
							index = idx,
							op = "delete",
							ok = false,
							error = `Cannot delete root/missing instance: {pathStr}`,
						})
					else
						local full = inst:GetFullName()
						local okDel, errDel = pcall(function()
							inst:Destroy()
						end)
						if okDel then
							table.insert(opResults, { index = idx, op = "delete", ok = true, path = full })
						else
							failedCount += 1
							table.insert(opResults, {
								index = idx,
								op = "delete",
								ok = false,
								path = full,
								error = tostring(errDel),
							})
						end
					end
				elseif op == "clone" then
					local pathStr = tostring(spec.path or "")
					local inst = StudioQuery.resolvePath(pathStr)
					local parentInst = if type(spec.parent) == "string" and spec.parent ~= ""
						then StudioQuery.resolvePath(spec.parent)
						else (if inst then inst.Parent else nil)
					if not inst or inst == game then
						failedCount += 1
						table.insert(opResults, { index = idx, op = "clone", ok = false, error = `Instance not found: {pathStr}` })
					elseif not parentInst or parentInst == game then
						failedCount += 1
						table.insert(opResults, { index = idx, op = "clone", ok = false, error = "Target parent not found" })
					else
						local okClone, cloned = pcall(function()
							return inst:Clone()
						end)
						if not okClone or not cloned then
							failedCount += 1
							table.insert(opResults, { index = idx, op = "clone", ok = false, error = "Clone failed (Archivable=false?)" })
						else
							if type(spec.name) == "string" and spec.name ~= "" then
								cloned.Name = spec.name
							end
							applyMutationsToInstance(cloned, spec, uProps, uAttrs, tAdd, tRem, errs)
							cloned.Parent = parentInst
							local item: { [string]: any } = {
								index = idx,
								op = "clone",
								ok = #errs == 0,
								path = cloned:GetFullName(),
							}
							if #errs > 0 then
								item.errors = errs
								failedCount += 1
							end
							table.insert(opResults, item)
						end
					end
				elseif op == "reparent" then
					local pathStr = tostring(spec.path or "")
					local parentPath = tostring(spec.parent or "")
					local inst = StudioQuery.resolvePath(pathStr)
					local parentInst = StudioQuery.resolvePath(parentPath)
					if not inst or inst == game or inst.Parent == game then
						failedCount += 1
						table.insert(opResults, { index = idx, op = "reparent", ok = false, error = `Invalid instance: {pathStr}` })
					elseif not parentInst or parentInst == game then
						failedCount += 1
						table.insert(opResults, { index = idx, op = "reparent", ok = false, error = `Parent not found: {parentPath}` })
					else
						local okRep, errRep = pcall(function()
							if type(spec.name) == "string" and spec.name ~= "" then
								inst.Name = spec.name
							end
							inst.Parent = parentInst
						end)
						if okRep then
							table.insert(opResults, { index = idx, op = "reparent", ok = true, path = inst:GetFullName() })
						else
							failedCount += 1
							table.insert(opResults, { index = idx, op = "reparent", ok = false, error = tostring(errRep) })
						end
					end
				elseif op == "select" then
					local targets: { Instance } = {}
					local rawPaths = if type(spec.paths) == "table" then spec.paths else (if spec.path then { spec.path } else {})
					for _, p in rawPaths do
						local inst = StudioQuery.resolvePath(tostring(p))
						if inst and inst ~= game then
							table.insert(targets, inst)
						else
							table.insert(errs, `Instance not found: {tostring(p)}`)
						end
					end
					Selection:Set(targets)
					local item: { [string]: any } = {
						index = idx,
						op = "select",
						ok = #errs == 0,
						selected = #targets,
					}
					if #errs > 0 then
						item.errors = errs
						failedCount += 1
					end
					table.insert(opResults, item)
				elseif op == "focus" then
					local pathStr = tostring(spec.path or "")
					local inst = if pathStr ~= "" then StudioQuery.resolvePath(pathStr) else workspace
					if not inst then
						failedCount += 1
						table.insert(opResults, { index = idx, op = "focus", ok = false, error = `Instance not found: {pathStr}` })
					else
						local okF, errF = focusCameraOn(inst, spec.cframe)
						if okF then
							table.insert(opResults, {
								index = idx,
								op = "focus",
								ok = true,
								path = if inst == game then "game" else inst:GetFullName(),
							})
						else
							failedCount += 1
							table.insert(opResults, { index = idx, op = "focus", ok = false, error = errF })
						end
					end
				else
					-- Default: "set"
					local pathStr = tostring(spec.path or "")
					local inst, lastValid, suggestions = StudioQuery.resolvePathDetailed(pathStr)
					if not inst or inst == game then
						failedCount += 1
						local item: { [string]: any } = {
							index = idx,
							op = "set",
							ok = false,
							error = `Instance not found: {pathStr}`,
						}
						if lastValid then
							item.lastValidPath = lastValid
						end
						if suggestions and #suggestions > 0 then
							item.closestChildren = suggestions
						end
						table.insert(opResults, item)
					else
						applyMutationsToInstance(inst, spec, uProps, uAttrs, tAdd, tRem, errs)
						local item: { [string]: any } = {
							index = idx,
							op = "set",
							ok = #errs == 0,
							path = inst:GetFullName(),
						}
						if #uProps > 0 then
							item.updatedProperties = uProps
						end
						if #uAttrs > 0 then
							item.updatedAttributes = uAttrs
						end
						if #errs > 0 then
							item.errors = errs
							failedCount += 1
						end
						table.insert(opResults, item)
					end
				end
			end
		end

		if isEditMode then
			recording.run(`Polaris: Batch Mutate ({#data.ops} ops)`, runBatch, false)
		else
			runBatch()
		end

		return {
			ok = failedCount == 0,
			count = #opResults,
			failed = failedCount,
			results = opResults,
		}
	end

	local pathStr = tostring(data.path or "")
	local inst, lastValid, suggestions = StudioQuery.resolvePathDetailed(pathStr)
	if not inst or inst == game then
		return notFoundPayload(pathStr, lastValid, suggestions)
	end

	local updatedProps: { string } = {}
	local updatedAttrs: { string } = {}
	local tagsAdded: { string } = {}
	local tagsRemoved: { string } = {}
	local errors: { string } = {}

	local function applyAll()
		applyMutationsToInstance(inst, data, updatedProps, updatedAttrs, tagsAdded, tagsRemoved, errors)
	end

	if isEditMode then
		recording.run(`Polaris: SetProps {inst.Name}`, applyAll, false)
	else
		applyAll()
	end

	local out: { [string]: any } = {
		ok = #errors == 0,
		path = inst:GetFullName(),
		updatedProperties = updatedProps,
	}
	if #updatedAttrs > 0 then
		out.updatedAttributes = updatedAttrs
	end
	if #tagsAdded > 0 then
		out.tagsAdded = tagsAdded
	end
	if #tagsRemoved > 0 then
		out.tagsRemoved = tagsRemoved
	end
	if #errors > 0 then
		out.errors = errors
	end
	return out
end

-- 1-shot Studio diagnostic audit (health, ui, perf, remotes, physics, all)
function StudioQuery.diagnose(data: any): { [string]: any }
	local scope = string.lower(tostring(data.scope or "all"))
	local maxIssues = math.clamp(tonumber(data.maxIssues) or 25, 1, 100)
	local customRoot: Instance? = nil
	if type(data.path) == "string" and data.path ~= "" and data.path ~= "game" then
		local inst, lastValid, suggestions = StudioQuery.resolvePathDetailed(data.path)
		if not inst then
			return notFoundPayload(data.path, lastValid, suggestions)
		end
		customRoot = inst
	end

	local wantHealth = scope == "all" or scope == "health"
	local wantUi = scope == "all" or scope == "ui"
	local wantPerf = scope == "all" or scope == "perf"
	local wantRemotes = scope == "all" or scope == "remotes"
	local wantPhysics = scope == "all" or scope == "physics"

	local scanned = 0
	local function yieldIfNeeded()
		scanned += 1
		if scanned % 1500 == 0 then
			task.wait()
		end
	end

	local studioMode = if not RunService:IsRunning()
		then "edit"
		elseif RunService:IsServer() then "server"
		else "client"

	local result: { [string]: any } = {
		ok = true,
		scope = scope,
		studioMode = studioMode,
		placeId = game.PlaceId,
		gameId = game.GameId,
		placeName = game.Name,
	}

	-- Collect top-level services once
	local function getServiceSafe(name: string): Instance?
		local ok, svc = pcall(function()
			return game:GetService(name)
		end)
		return if ok then svc else nil
	end

	if wantHealth or wantPerf then
		local totalMb = 0
		pcall(function()
			totalMb = round2(Stats:GetTotalMemoryUsageMb())
		end)
		result.memoryMb = totalMb
		result.instanceCount = Stats.InstanceCount
	end

	-- Health + script/remote inventory pass
	if wantHealth or wantRemotes then
		local scriptCounts = { server = 0, client = 0, module = 0, disabled = 0 }
		local remoteList: { { name: string, class: string, path: string, serverRefs: number, clientRefs: number } } = {}
		local remoteByName: { [string]: { any } } = {}
		local allScripts: { { inst: LuaSourceContainer, side: string } } = {}
		local partCount = 0
		local guiCount = 0

		local roots: { Instance } = {}
		if customRoot then
			table.insert(roots, customRoot)
		else
			for _, svcName in COMMON_ROOT_SERVICES do
				local svc = getServiceSafe(svcName)
				if svc then
					table.insert(roots, svc)
				end
			end
		end

		local function walkInventory(inst: Instance)
			yieldIfNeeded()
			if inst:IsA("BasePart") then
				partCount += 1
			elseif inst:IsA("ScreenGui") then
				guiCount += 1
			elseif inst:IsA("Script") and not inst:IsA("LocalScript") then
				scriptCounts.server += 1
				if not inst.Enabled then
					scriptCounts.disabled += 1
				end
				if wantRemotes then
					table.insert(allScripts, { inst = inst, side = "server" })
				end
			elseif inst:IsA("LocalScript") then
				scriptCounts.client += 1
				if not inst.Enabled then
					scriptCounts.disabled += 1
				end
				if wantRemotes then
					table.insert(allScripts, { inst = inst, side = "client" })
				end
			elseif inst:IsA("ModuleScript") then
				scriptCounts.module += 1
				if wantRemotes then
					table.insert(allScripts, { inst = inst, side = "module" })
				end
			elseif
				inst:IsA("RemoteEvent")
				or inst:IsA("RemoteFunction")
				or inst:IsA("UnreliableRemoteEvent")
				or inst:IsA("BindableEvent")
				or inst:IsA("BindableFunction")
			then
				local entry = {
					name = inst.Name,
					class = inst.ClassName,
					path = inst:GetFullName(),
					serverRefs = 0,
					clientRefs = 0,
				}
				table.insert(remoteList, entry)
				local bucket = remoteByName[inst.Name]
				if not bucket then
					bucket = {}
					remoteByName[inst.Name] = bucket
				end
				table.insert(bucket, entry)
			end

			for _, child in inst:GetChildren() do
				walkInventory(child)
			end
		end

		for _, r in roots do
			walkInventory(r)
		end

		if wantHealth then
			local logSummary = LogCapture.summary(8)
			local lightingTech = "Unknown"
			pcall(function()
				lightingTech = Lighting.Technology.Name
			end)
			result.health = {
				scripts = scriptCounts,
				parts = partCount,
				screenGuis = guiCount,
				remotes = #remoteList,
				lightingTech = lightingTech,
				streamingEnabled = workspace.StreamingEnabled,
				logs = logSummary,
			}
		end

		if wantRemotes then
			-- Scan script sources for references to remote names
			for _, sEntry in allScripts do
				yieldIfNeeded()
				local okSrc, src = Dom.readProperty(sEntry.inst, "Source")
				if okSrc and type(src) == "string" and #src > 0 then
					for rName, entries in pairs(remoteByName) do
						if #rName >= 2 and string.find(src, rName, 1, true) then
							for _, rEntry in entries do
								if sEntry.side == "server" then
									rEntry.serverRefs += 1
								elseif sEntry.side == "client" then
									rEntry.clientRefs += 1
								else
									-- ModuleScript can serve either side; count lightly on both if referenced
									if string.find(src, "OnServerEvent", 1, true) or string.find(src, "OnServerInvoke", 1, true) or string.find(src, "FireClient", 1, true) or string.find(src, "FireAllClients", 1, true) then
										rEntry.serverRefs += 1
									end
									if string.find(src, "FireServer", 1, true) or string.find(src, "InvokeServer", 1, true) or string.find(src, "OnClientEvent", 1, true) then
										rEntry.clientRefs += 1
									end
									if rEntry.serverRefs == 0 and rEntry.clientRefs == 0 then
										rEntry.serverRefs += 1
										rEntry.clientRefs += 1
									end
								end
							end
						end
					end
				end
			end

			local orphans: { any } = {}
			local cappedRemotes: { any } = {}
			for idx, rEntry in remoteList do
				if idx <= maxIssues then
					table.insert(cappedRemotes, rEntry)
				end
				local isRemote = rEntry.class == "RemoteEvent"
					or rEntry.class == "RemoteFunction"
					or rEntry.class == "UnreliableRemoteEvent"
				if isRemote and (rEntry.serverRefs == 0 or rEntry.clientRefs == 0) then
					if #orphans < maxIssues then
						local reason = if rEntry.serverRefs == 0 and rEntry.clientRefs == 0
							then "unused"
							elseif rEntry.serverRefs == 0 then "no-server-ref"
							else "no-client-ref"
						table.insert(orphans, {
							path = rEntry.path,
							class = rEntry.class,
							reason = reason,
						})
					end
				end
			end
			result.remotes = {
				total = #remoteList,
				orphanCount = #orphans,
				orphans = orphans,
				items = if scope == "remotes" then cappedRemotes else nil,
			}
		end
	end

	-- UI QA pass
	if wantUi then
		local uiRoot: Instance? = customRoot
		if not uiRoot then
			if studioMode == "client" and Players.LocalPlayer then
				uiRoot = Players.LocalPlayer:FindFirstChildOfClass("PlayerGui")
			end
			if not uiRoot then
				uiRoot = getServiceSafe("StarterGui")
			end
		end

		local uiStats = {
			screenGuis = 0,
			disabledGuis = 0,
			guiObjects = 0,
			offsetCount = 0,
			textClippedCount = 0,
			emptyImageCount = 0,
			zeroSizeCount = 0,
		}
		local uiIssues: { { kind: string, path: string, detail: string } } = {}
		local function pushUiIssue(kind: string, inst: Instance, detail: string)
			if #uiIssues < maxIssues then
				table.insert(uiIssues, {
					kind = kind,
					path = inst:GetFullName(),
					detail = detail,
				})
			end
		end

		if uiRoot then
			local function walkUi(inst: Instance)
				yieldIfNeeded()
				if inst:IsA("ScreenGui") then
					uiStats.screenGuis += 1
					if not inst.Enabled then
						uiStats.disabledGuis += 1
					end
				elseif inst:IsA("GuiObject") then
					uiStats.guiObjects += 1
					if inst.Visible then
						local sz = inst.Size
						local pos = inst.Position
						if sz.X.Offset ~= 0 or sz.Y.Offset ~= 0 or pos.X.Offset ~= 0 or pos.Y.Offset ~= 0 then
							uiStats.offsetCount += 1
							pushUiIssue(
								"offset",
								inst,
								`Size=({round2(sz.X.Scale)},{sz.X.Offset},{round2(sz.Y.Scale)},{sz.Y.Offset}) Pos=({round2(pos.X.Scale)},{pos.X.Offset},{round2(pos.Y.Scale)},{pos.Y.Offset})`
							)
						end
						if sz.X.Scale == 0 and sz.X.Offset == 0 and sz.Y.Scale == 0 and sz.Y.Offset == 0 then
							uiStats.zeroSizeCount += 1
							pushUiIssue("zero-size", inst, "Size is (0,0,0,0) while Visible=true")
						end
						if inst:IsA("TextLabel") or inst:IsA("TextButton") then
							if inst.Text ~= "" and not inst.TextScaled and not inst.TextFits then
								uiStats.textClippedCount += 1
								pushUiIssue("text-clipped", inst, `TextFits=false ("{string.sub(inst.Text, 1, 32)}")`)
							end
						elseif inst:IsA("ImageLabel") or inst:IsA("ImageButton") then
							if inst.Image == "" or inst.Image == "rbxassetid://0" then
								uiStats.emptyImageCount += 1
								pushUiIssue("empty-image", inst, "Visible ImageLabel/Button has empty Image")
							end
						end
					end
				end
				for _, child in inst:GetChildren() do
					walkUi(child)
				end
			end
			walkUi(uiRoot)
		end

		result.ui = {
			root = if uiRoot then uiRoot:GetFullName() else "StarterGui",
			stats = uiStats,
			issues = uiIssues,
		}
	end

	-- Performance & Physics pass
	if wantPerf or wantPhysics then
		local perfRoot: Instance = customRoot or workspace
		local totalParts = 0
		local unanchoredParts = 0
		local shadowParts = 0
		local preciseMeshes = 0
		local meshParts = 0
		local activeParticles = 0
		local totalParticleRate = 0
		local shadowLights = 0
		local humanoids = 0
		local constraints = 0
		local preciseSamples: { string } = {}
		local unanchoredSamples: { string } = {}

		local function walkWorld(inst: Instance)
			yieldIfNeeded()
			if inst:IsA("BasePart") then
				totalParts += 1
				if not inst.Anchored then
					unanchoredParts += 1
					if #unanchoredSamples < 10 then
						table.insert(unanchoredSamples, inst:GetFullName())
					end
				end
				if inst.CastShadow then
					shadowParts += 1
				end
				if inst:IsA("MeshPart") then
					meshParts += 1
					if inst.CollisionFidelity == Enum.CollisionFidelity.PreciseConvexDecomposition then
						preciseMeshes += 1
						if #preciseSamples < 10 then
							table.insert(preciseSamples, inst:GetFullName())
						end
					end
				end
			elseif inst:IsA("ParticleEmitter") then
				if inst.Enabled then
					activeParticles += 1
					totalParticleRate += inst.Rate
				end
			elseif inst:IsA("Light") then
				if inst.Enabled and inst.Shadows then
					shadowLights += 1
				end
			elseif inst:IsA("Humanoid") then
				humanoids += 1
			elseif inst:IsA("Constraint") then
				constraints += 1
			end

			for _, child in inst:GetChildren() do
				walkWorld(child)
			end
		end

		walkWorld(perfRoot)

		if wantPerf then
			result.perf = {
				root = perfRoot:GetFullName(),
				parts = totalParts,
				unanchored = unanchoredParts,
				castShadowParts = shadowParts,
				meshParts = meshParts,
				preciseCollisionMeshes = preciseMeshes,
				preciseSamples = if #preciseSamples > 0 then preciseSamples else nil,
				activeParticles = activeParticles,
				totalParticleRate = round2(totalParticleRate),
				shadowLights = shadowLights,
				humanoids = humanoids,
				contacts = Stats.ContactsCount,
				movingPrimitives = Stats.MovingPrimitivesCount,
			}
		end

		if wantPhysics then
			local groups: { string } = {}
			pcall(function()
				for _, g in PhysicsService:GetRegisteredCollisionGroups() do
					table.insert(groups, g.name)
				end
			end)
			result.physics = {
				gravity = round2(workspace.Gravity),
				streamingEnabled = workspace.StreamingEnabled,
				unanchoredParts = unanchoredParts,
				unanchoredSamples = if #unanchoredSamples > 0 then unanchoredSamples else nil,
				constraints = constraints,
				collisionGroups = groups,
			}
		end
	end

	return result
end

local function isGuiEffectivelyVisible(gui: Instance): boolean
	local cur: Instance? = gui
	while cur do
		if cur:IsA("LayerCollector") then
			if not cur.Enabled then
				return false
			end
			return true
		elseif cur:IsA("GuiObject") then
			if not cur.Visible then
				return false
			end
		end
		cur = cur.Parent
	end
	return false
end

local function isShadowGuiName(name: string): boolean
	local low = string.lower(name)
	return low == "shadow" or string.sub(low, -7) == "_shadow"
end

local function isExcludedFromOverlap(obj: GuiObject): boolean
	if isShadowGuiName(obj.Name) then
		return true
	end
	if obj:IsA("Frame") and obj.BackgroundTransparency >= 0.99 then
		return true
	end
	if (obj:IsA("ImageLabel") or obj:IsA("ImageButton"))
		and obj.BackgroundTransparency >= 0.99
		and (obj.Image == "" or obj.ImageTransparency >= 0.95)
	then
		return true
	end
	if (obj:IsA("TextLabel") or obj:IsA("TextButton") or obj:IsA("TextBox"))
		and obj.BackgroundTransparency >= 0.99
		and (obj.Text == "" or obj.TextTransparency >= 0.95)
	then
		return true
	end
	return false
end

local function isGuiVisualLeaf(obj: Instance): boolean
	if not obj:IsA("GuiObject") or isExcludedFromOverlap(obj) then
		return false
	end
	if obj:IsA("TextLabel") or obj:IsA("TextButton") or obj:IsA("TextBox") then
		return obj.Text ~= "" and obj.TextTransparency < 0.95
	end
	if obj:IsA("ImageButton") then
		return obj.ImageTransparency < 0.95 or obj.BackgroundTransparency < 0.95
	end
	return false
end

local function isAncestorOrDescendant(a: Instance, b: Instance): boolean
	return a:IsDescendantOf(b) or b:IsDescendantOf(a)
end

local function getDarkGradientMinLuminance(grad: UIGradient): number?
	if not grad.Enabled then
		return nil
	end
	local ok, keypoints = pcall(function()
		return grad.Color.Keypoints
	end)
	if not ok or type(keypoints) ~= "table" or #keypoints == 0 then
		return nil
	end
	local minLum = 1.0
	for _, kp in keypoints do
		local c = kp.Value
		local lum = 0.2126 * c.R + 0.7152 * c.G + 0.0722 * c.B
		if lum < minLum then
			minLum = lum
		end
	end
	return minLum
end

local function runNativeUiCheck(): { [string]: any }
	local lp = Players.LocalPlayer
	local playerGui = if lp then lp:FindFirstChildOfClass("PlayerGui") else nil

	local issues: { { [string]: any } } = {}
	local textOverflowCount = 0
	local overlapCount = 0
	local darkGradientCount = 0
	local screenInsetsCount = 0
	local maxIssues = 60

	local function pushIssue(entry: { [string]: any })
		if #issues < maxIssues then
			table.insert(issues, entry)
		end
	end

	local starterOri = tostring(StarterGui.ScreenOrientation)
	local playerOri = if playerGui then tostring(playerGui.ScreenOrientation) else starterOri
	local sensorOrientation = (StarterGui.ScreenOrientation == Enum.ScreenOrientation.Sensor)
		or (playerGui ~= nil and playerGui.ScreenOrientation == Enum.ScreenOrientation.Sensor)

	if sensorOrientation then
		pushIssue({
			kind = "sensorOrientation",
			severity = "error",
			path = if playerGui then playerGui:GetFullName() else "StarterGui",
			detail = "ScreenOrientation is Sensor (rotates unpredictably on mobile; lock LandscapeSensor or Portrait)",
		})
	end

	local function isExemptFromCoreUISafeInsets(gui: ScreenGui): boolean
		if string.find(string.lower(gui.Name), "backdrop", 1, true) ~= nil then
			return true
		end
		local okAttr, allowFull = pcall(function()
			return gui:GetAttribute("AllowFullScreenInsets")
		end)
		return okAttr and allowFull == true
	end

	if playerGui then
		for _, gui in playerGui:GetChildren() do
			if gui:IsA("ScreenGui") and gui.Enabled then
				local okInsets, insets = pcall(function()
					return gui.ScreenInsets
				end)
				if
					okInsets
					and insets ~= Enum.ScreenInsets.CoreUISafeInsets
					and not isExemptFromCoreUISafeInsets(gui)
				then
					screenInsetsCount += 1
					pushIssue({
						kind = "screenInsets",
						severity = "error",
						path = gui:GetFullName(),
						screenInsets = tostring(insets),
						expected = "Enum.ScreenInsets.CoreUISafeInsets",
						detail = "ScreenGui.ScreenInsets is "
							.. tostring(insets)
							.. " instead of CoreUISafeInsets (risks TopBar/notch overlap)",
					})
				end

				local boxes: { { inst: GuiObject, x1: number, y1: number, x2: number, y2: number, area: number } } = {}
				for _, desc in gui:GetDescendants() do
					if desc:IsA("GuiObject") and isGuiEffectivelyVisible(desc) then
						local sz = desc.AbsoluteSize
						local pos = desc.AbsolutePosition
						if sz.X >= 2 and sz.Y >= 2 then
							if
								(desc:IsA("TextLabel") or desc:IsA("TextButton") or desc:IsA("TextBox"))
								and desc.Text ~= ""
								and desc.TextTransparency < 0.95
							then
								local fits = (desc :: any).TextFits
								if not fits then
									textOverflowCount += 1
									local tb = (desc :: any).TextBounds
									pushIssue({
										kind = "textOverflow",
										severity = "error",
										path = desc:GetFullName(),
										text = string.sub((desc :: any).Text, 1, 60),
										size = { x = math.floor(sz.X + 0.5), y = math.floor(sz.Y + 0.5) },
										textBounds = { x = math.floor(tb.X + 0.5), y = math.floor(tb.Y + 0.5) },
									})
								end

								if desc:IsA("TextButton") then
									local grad = desc:FindFirstChildOfClass("UIGradient")
									if grad then
										local minLum = getDarkGradientMinLuminance(grad)
										if minLum ~= nil and minLum < 0.45 then
											darkGradientCount += 1
											pushIssue({
												kind = "darkGradientOnTextButton",
												severity = "error",
												path = desc:GetFullName(),
												gradient = grad.Name,
												minLuminance = round2(minLum),
												detail = "Dark UIGradient directly on TextButton with Text ~= '' darkens button text; move UIGradient to a child Frame",
											})
										end
									end
								end
							end

							if isGuiVisualLeaf(desc) then
								table.insert(boxes, {
									inst = desc,
									x1 = pos.X,
									y1 = pos.Y,
									x2 = pos.X + sz.X,
									y2 = pos.Y + sz.Y,
									area = sz.X * sz.Y,
								})
							end
						end
					end
				end

				for i = 1, #boxes do
					local a = boxes[i]
					for j = i + 1, #boxes do
						local b = boxes[j]
						if not isAncestorOrDescendant(a.inst, b.inst) then
							local ix = math.min(a.x2, b.x2) - math.max(a.x1, b.x1)
							local iy = math.min(a.y2, b.y2) - math.max(a.y1, b.y1)
							if ix > 4 and iy > 4 then
								local interArea = ix * iy
								local minArea = math.min(a.area, b.area)
								if minArea > 0 and (interArea / minArea) >= 0.15 then
									overlapCount += 1
									pushIssue({
										kind = "overlap",
										severity = "error",
										a = a.inst:GetFullName(),
										b = b.inst:GetFullName(),
										overlapPx = { w = math.floor(ix + 0.5), h = math.floor(iy + 0.5) },
									})
								end
							end
						end
					end
				end
			end
		end
	end

	local totalIssues = textOverflowCount
		+ overlapCount
		+ darkGradientCount
		+ screenInsetsCount
		+ (if sensorOrientation then 1 else 0)

	return {
		ok = totalIssues == 0,
		screenOrientation = playerOri,
		starterOrientation = starterOri,
		sensorOrientation = sensorOrientation,
		textOverflowCount = textOverflowCount,
		overlapCount = overlapCount,
		darkGradientCount = darkGradientCount,
		screenInsetsCount = screenInsetsCount,
		issueCount = totalIssues,
		issues = issues,
	}
end

-- Native smoke-play probe (zero loadstring dependency): collects playerPos, void check,
-- optional UI audit, and engine/asset/script logs directly inside compiled plugin code.
function StudioQuery.smokeProbe(data: any): { [string]: any }
	local voidY = tonumber(data.voidY) or -50
	local waitCharSec = math.clamp(tonumber(data.waitCharacterSec) or 2.5, 0, 10)
	local checkUi = data.checkUi == true
	local collectLogs = data.collectLogs ~= false
	local sinceTs = if type(data.sinceTs) == "number" and data.sinceTs > 0 then data.sinceTs else nil

	local role = if not RunService:IsRunning()
		then "edit"
		elseif RunService:IsServer() then "server"
		else "client"

	local deadline = os.clock() + waitCharSec
	local lp: Player? = Players.LocalPlayer or Players:GetPlayers()[1]
	while not lp and os.clock() < deadline do
		task.wait(0.1)
		lp = Players.LocalPlayer or Players:GetPlayers()[1]
	end

	local char: Model? = if lp then lp.Character else nil
	local hrp: BasePart? = nil
	if lp then
		while os.clock() < deadline do
			char = lp.Character
			if char then
				local found = char:FindFirstChild("HumanoidRootPart")
					or char.PrimaryPart
					or char:FindFirstChildWhichIsA("BasePart")
				if found and found:IsA("BasePart") then
					hrp = found
					break
				end
			end
			task.wait(0.1)
		end
		if not hrp and char then
			local found = char:FindFirstChild("HumanoidRootPart")
				or char.PrimaryPart
				or char:FindFirstChildWhichIsA("BasePart")
			if found and found:IsA("BasePart") then
				hrp = found
			end
		end
	end

	local res: { [string]: any } = {
		ok = true,
		native = true,
		role = role,
		hasPlayer = lp ~= nil,
		playerName = if lp then lp.Name else nil,
		spawned = false,
		fellToVoid = false,
	}

	if hrp then
		local p = hrp.Position
		res.spawned = true
		res.playerPos = { x = round2(p.X), y = round2(p.Y), z = round2(p.Z) }
		res.fellToVoid = p.Y < voidY
	end

	if char then
		local hum = char:FindFirstChildOfClass("Humanoid")
		if hum then
			res.humanoidHealth = round2(hum.Health)
			local okState, st = pcall(function()
				return hum:GetState().Name
			end)
			if okState then
				res.humanoidState = st
			end
		end
	end

	local serverLogs: { { [string]: any } } = {}
	if collectLogs then
		local logRes = LogCapture.query("warn", 200, nil, false, sinceTs, true)
		if type(logRes.logs) == "table" then
			serverLogs = logRes.logs
		end
	end

	if role == "server" then
		-- Bridge Client UI check + Client LogService via RemoteFunction/RemoteEvent relay
		-- (Roblox blocks HttpService in Client DM during Play Solo).
		local relayRes = PlaytestClientRelay.runProbe(checkUi, collectLogs, sinceTs, 6.0)
		res.clientRelay = relayRes.clientRelay == true or PlaytestClientRelay.isReady()
		if checkUi then
			if type(relayRes.uiCheck) == "table" then
				res.uiCheck = relayRes.uiCheck
			else
				res.uiCheck = {
					ok = false,
					error = tostring(relayRes.error or "Client relay did not return uiCheck"),
				}
			end
		end
		if collectLogs then
			local combined: { { [string]: any } } = {}
			for _, e in serverLogs do
				table.insert(combined, e)
			end
			if type(relayRes.logs) == "table" then
				for _, ce in relayRes.logs do
					table.insert(combined, ce)
				end
			end
			res.logs = combined
		end
	else
		if checkUi then
			local uiOk, uiRes = pcall(runNativeUiCheck)
			if uiOk then
				res.uiCheck = uiRes
			else
				res.uiCheck = {
					ok = false,
					error = tostring(uiRes),
				}
			end
		end
		if collectLogs then
			res.logs = serverLogs
		end
	end

	return res
end

local function parseAssetIdFromString(raw: any): (number?, string?)
	if type(raw) ~= "string" or raw == "" then
		return nil, nil
	end
	local digits = string.match(raw, "rbxassetid://(%d+)")
		or string.match(raw, "asset/%?id=(%d+)")
		or string.match(raw, "rbxthumb://type=Asset&id=(%d+)")
		or string.match(raw, "^(%d+)$")
	if not digits then
		return nil, nil
	end
	local num = tonumber(digits)
	if not num or num <= 0 then
		return nil, nil
	end
	return num, "rbxassetid://" .. digits
end

local function readAssetPropString(inst: Instance, prop: string): string?
	local ok, val = pcall(function()
		return (inst :: any)[prop]
	end)
	if ok and type(val) == "string" and val ~= "" then
		return val
	end
	-- Fallback to *Content (Content.Uri) for SurfaceAppearance / ImageLabel modern properties
	local okC, cval = pcall(function()
		return (inst :: any)[prop .. "Content"]
	end)
	if okC and cval ~= nil then
		local okUri, uri = pcall(function()
			return (cval :: any).Uri
		end)
		if okUri and type(uri) == "string" and uri ~= "" then
			return uri
		end
	end
	return nil
end

local function writeAssetPropString(inst: Instance, prop: string, newUrl: string): (boolean, string?)
	local ok, err = pcall(function()
		(inst :: any)[prop] = newUrl
	end)
	if ok then
		return true, nil
	end
	local contentGlobal = (getfenv(0) :: any).Content
	if contentGlobal and type(contentGlobal.fromUri) == "function" then
		local okC, errC = pcall(function()
			(inst :: any)[prop .. "Content"] = contentGlobal.fromUri(newUrl)
		end)
		if okC then
			return true, nil
		end
		return false, tostring(errC or err)
	end
	return false, tostring(err)
end

local function getProductInfoCached(id: number): { ok: boolean, assetTypeId: number?, name: string?, err: string? }
	local cached = productInfoCache[id]
	if cached then
		return cached
	end
	local ok, info = pcall(function()
		return MarketplaceService:GetProductInfo(id)
	end)
	if ok and type(info) == "table" then
		local entry = {
			ok = true,
			assetTypeId = tonumber(info.AssetTypeId),
			name = if type(info.Name) == "string" then info.Name else nil,
			err = nil,
		}
		productInfoCache[id] = entry
		return entry
	else
		return {
			ok = false,
			assetTypeId = nil,
			name = nil,
			err = tostring(info),
		}
	end
end

local function resolveDecalToImageCached(decalId: number): (number?, string?)
	local cached = decalResolveCache[decalId]
	if cached and cached.checked then
		return cached.imageId, cached.imageUrl
	end

	local resolvedId: number? = nil
	local resolvedUrl: string? = nil

	local okObj, objs = pcall(function()
		return game:GetObjects("rbxassetid://" .. tostring(decalId))
	end)
	if okObj and type(objs) == "table" and objs[1] then
		local first = objs[1]
		local decal: Instance? = if first:IsA("Decal") then first else first:FindFirstChildWhichIsA("Decal", true)
		if decal and decal:IsA("Decal") then
			local tex = decal.Texture
			local imgId, imgUrl = parseAssetIdFromString(tex)
			if imgId and imgUrl and imgId ~= decalId then
				resolvedId = imgId
				resolvedUrl = imgUrl
			end
		end
		for _, o in objs do
			pcall(function()
				o:Destroy()
			end)
		end
	end

	decalResolveCache[decalId] = {
		imageId = resolvedId,
		imageUrl = resolvedUrl,
		checked = true,
	}
	return resolvedId, resolvedUrl
end

local ASSET_TYPE_NAMES: { [number]: string } = {
	[1] = "Image",
	[3] = "Audio",
	[4] = "Mesh",
	[10] = "Model",
	[11] = "Shirt",
	[12] = "Pants",
	[13] = "Decal",
	[24] = "Animation",
	[40] = "MeshPart",
}

-- Native Studio asset validator & DecalId -> ImageId resolver (zero loadstring).
-- Scans SurfaceAppearance, ImageLabel, ImageButton, MeshPart.TextureID, etc. directly in Studio.
function StudioQuery.resolveAssets(data: any, withUndo: boolean?): { [string]: any }
	local fix = data.fix == true
	local checkAll = data.checkAll == true
	local maxInstances = math.clamp(tonumber(data.maxInstances) or 20000, 100, 100000)

	local roots: { Instance } = {}
	if type(data.path) == "string" and data.path ~= "" and data.path ~= "game" then
		local inst, lastValid, suggestions = StudioQuery.resolvePathDetailed(data.path)
		if not inst then
			return notFoundPayload(data.path, lastValid, suggestions)
		end
		table.insert(roots, inst)
	else
		local defaultServices = {
			"Workspace",
			"ReplicatedStorage",
			"ServerStorage",
			"StarterGui",
			"StarterPack",
			"StarterPlayer",
			"Lighting",
		}
		for _, svcName in defaultServices do
			local ok, svc = pcall(function()
				return game:GetService(svcName)
			end)
			if ok and svc then
				table.insert(roots, svc)
			end
		end
	end

	type FoundRef = {
		inst: Instance,
		path: string,
		className: string,
		property: string,
		assetId: number,
		assetUrl: string,
	}

	local refs: { FoundRef } = {}
	local uniqueIdsMap: { [number]: boolean } = {}
	local uniqueIds: { number } = {}
	local scannedInstances = 0

	local function addUniqueId(id: number)
		if not uniqueIdsMap[id] then
			uniqueIdsMap[id] = true
			table.insert(uniqueIds, id)
		end
	end

	-- Accept explicit IDs to resolve on demand
	local explicitIds: { number } = {}
	if type(data.ids) == "table" then
		for _, rawId in data.ids do
			local num = tonumber(rawId)
			if not num and type(rawId) == "string" then
				num = parseAssetIdFromString(rawId)
			end
			if num and num > 0 then
				table.insert(explicitIds, num)
				addUniqueId(num)
			end
		end
	end

	local skipScan = #explicitIds > 0 and (type(data.path) ~= "string" or data.path == "")

	local function checkProps(inst: Instance, props: { string })
		for _, prop in props do
			local raw = readAssetPropString(inst, prop)
			if raw then
				local id, normUrl = parseAssetIdFromString(raw)
				if id and normUrl then
					table.insert(refs, {
						inst = inst,
						path = inst:GetFullName(),
						className = inst.ClassName,
						property = prop,
						assetId = id,
						assetUrl = normUrl,
					})
					addUniqueId(id)
				end
			end
		end
	end

	if not skipScan then
		local function walk(inst: Instance)
			if scannedInstances >= maxInstances then
				return
			end
			scannedInstances += 1
			if scannedInstances % 1500 == 0 then
				task.wait()
			end

			local cls = inst.ClassName
			if cls == "SurfaceAppearance" then
				checkProps(inst, { "ColorMap", "NormalMap", "MetalnessMap", "RoughnessMap" })
			elseif cls == "ImageLabel" then
				checkProps(inst, { "Image" })
			elseif cls == "ImageButton" then
				checkProps(inst, { "Image", "HoverImage", "PressedImage" })
			elseif cls == "MeshPart" then
				checkProps(inst, { "TextureID" })
			elseif cls == "SpecialMesh" or cls == "FileMesh" then
				checkProps(inst, { "TextureId" })
			elseif cls == "ParticleEmitter" or cls == "Beam" or cls == "Trail" then
				checkProps(inst, { "Texture" })
			elseif checkAll then
				if cls == "Texture" then
					checkProps(inst, { "Texture" })
				elseif cls == "Sky" then
					checkProps(inst, {
						"SkyboxBk",
						"SkyboxDn",
						"SkyboxFt",
						"SkyboxLf",
						"SkyboxRt",
						"SkyboxUp",
						"MoonTextureId",
						"SunTextureId",
					})
				elseif cls == "Shirt" then
					checkProps(inst, { "ShirtTemplate" })
				elseif cls == "Pants" then
					checkProps(inst, { "PantsTemplate" })
				end
			end

			for _, child in inst:GetChildren() do
				walk(child)
			end
		end

		for _, root in roots do
			walk(root)
		end
	end

	-- Query MarketplaceService + GetObjects concurrently in waves of 8
	local infoById: { [number]: { ok: boolean, assetTypeId: number?, name: string?, err: string? } } = {}
	local resolvedById: { [number]: { imageId: number, imageUrl: string } } = {}

	local BATCH_SIZE = 8
	for startIdx = 1, #uniqueIds, BATCH_SIZE do
		local endIdx = math.min(startIdx + BATCH_SIZE - 1, #uniqueIds)
		local remaining = endIdx - startIdx + 1
		for idx = startIdx, endIdx do
			local id = uniqueIds[idx]
			task.spawn(function()
				local info = getProductInfoCached(id)
				infoById[id] = info
				local isDecal = info.assetTypeId == 13
				local shouldTryResolve = isDecal or (not info.ok) or (#explicitIds > 0)
				if shouldTryResolve then
					local imgId, imgUrl = resolveDecalToImageCached(id)
					if imgId and imgUrl then
						resolvedById[id] = { imageId = imgId, imageUrl = imgUrl }
					end
				end
				remaining -= 1
			end)
		end
		local waveDeadline = os.clock() + 12
		while remaining > 0 and os.clock() < waveDeadline do
			task.wait(0.03)
		end
	end

	local issues: { { [string]: any } } = {}
	local resolvedImages: { { [string]: any } } = {}
	local resolvedSeen: { [number]: boolean } = {}
	local decalCount = 0
	local mismatchCount = 0
	local inaccessibleCount = 0

	local toFix: { { ref: FoundRef, newUrl: string, issue: { [string]: any } } } = {}

	for _, ref in refs do
		local info = infoById[ref.assetId]
		local resImg = resolvedById[ref.assetId]
		local assetTypeId = if info then info.assetTypeId else nil
		local isDecal = (assetTypeId == 13) or (resImg ~= nil)

		if isDecal then
			decalCount += 1
			local issue: { [string]: any } = {
				severity = "error",
				kind = "decal_instead_of_image",
				path = ref.path,
				className = ref.className,
				property = ref.property,
				assetId = ref.assetId,
				assetUrl = ref.assetUrl,
				assetTypeId = assetTypeId or 13,
				assetTypeName = "Decal",
				assetName = if info then info.name else nil,
				resolvedImageId = if resImg then resImg.imageId else nil,
				resolvedImageUrl = if resImg then resImg.imageUrl else nil,
				message = if resImg
					then `{ref.className}.{ref.property} uses DecalId {ref.assetId} instead of ImageId; replace with {resImg.imageUrl}`
					else `{ref.className}.{ref.property} uses DecalId {ref.assetId} instead of an ImageId (will fail in Play with 'Asset type does not match requested type')`,
			}
			table.insert(issues, issue)
			if resImg then
				if not resolvedSeen[ref.assetId] then
					resolvedSeen[ref.assetId] = true
					table.insert(resolvedImages, {
						decalId = ref.assetId,
						imageId = resImg.imageId,
						decalUrl = ref.assetUrl,
						imageUrl = resImg.imageUrl,
						source = "studio",
					})
				end
				if fix then
					table.insert(toFix, { ref = ref, newUrl = resImg.imageUrl, issue = issue })
				end
			end
		elseif assetTypeId ~= nil and assetTypeId ~= 1 then
			mismatchCount += 1
			local typeName = ASSET_TYPE_NAMES[assetTypeId] or ("Type#" .. tostring(assetTypeId))
			table.insert(issues, {
				severity = "error",
				kind = "asset_type_mismatch",
				path = ref.path,
				className = ref.className,
				property = ref.property,
				assetId = ref.assetId,
				assetUrl = ref.assetUrl,
				assetTypeId = assetTypeId,
				assetTypeName = typeName,
				assetName = if info then info.name else nil,
				message = `{ref.className}.{ref.property} expects Image (type 1) but got {typeName} (type {assetTypeId}) for {ref.assetUrl}`,
			})
		elseif checkAll and info and not info.ok then
			inaccessibleCount += 1
			table.insert(issues, {
				severity = "warning",
				kind = "studio_inaccessible",
				path = ref.path,
				className = ref.className,
				property = ref.property,
				assetId = ref.assetId,
				assetUrl = ref.assetUrl,
				message = info.err or `GetProductInfo failed for {ref.assetUrl}`,
			})
		end
	end

	-- Explicit ID resolution summary
	local resolvedIds: { { [string]: any } } = {}
	for _, id in explicitIds do
		local info = infoById[id]
		local resImg = resolvedById[id]
		local assetTypeId = if info then info.assetTypeId else nil
		if resImg and not resolvedSeen[id] then
			resolvedSeen[id] = true
			table.insert(resolvedImages, {
				decalId = id,
				imageId = resImg.imageId,
				decalUrl = "rbxassetid://" .. tostring(id),
				imageUrl = resImg.imageUrl,
				source = "studio",
			})
		end
		table.insert(resolvedIds, {
			assetId = id,
			assetUrl = "rbxassetid://" .. tostring(id),
			assetTypeId = assetTypeId,
			assetTypeName = if assetTypeId then (ASSET_TYPE_NAMES[assetTypeId] or ("Type#" .. tostring(assetTypeId))) else nil,
			name = if info then info.name else nil,
			isDecal = (assetTypeId == 13) or (resImg ~= nil),
			isImage = assetTypeId == 1,
			resolvedImageId = if resImg then resImg.imageId else nil,
			resolvedImageUrl = if resImg then resImg.imageUrl else nil,
			error = if info and not info.ok then info.err else nil,
		})
	end

	-- Optional auto-fix in Edit mode with ChangeHistoryService undo recording
	local fixedCount = 0
	local fixFailedCount = 0
	if fix and #toFix > 0 then
		if RunService:IsRunning() then
			for _, item in toFix do
				item.issue.fixed = false
				item.issue.fixError = "Cannot auto-fix while Studio is in Playtest"
				fixFailedCount += 1
			end
		else
			local function applyFixes()
				for _, item in toFix do
					local okWrite, errWrite = writeAssetPropString(item.ref.inst, item.ref.property, item.newUrl)
					if okWrite then
						item.issue.fixed = true
						fixedCount += 1
					else
						item.issue.fixed = false
						item.issue.fixError = errWrite
						fixFailedCount += 1
					end
				end
			end
			if withUndo ~= false then
				recording.run("Polaris: Resolve Assets", applyFixes, false)
			else
				applyFixes()
			end
		end
	end

	local remainingErrors = (decalCount - fixedCount) + mismatchCount

	-- Execution succeeded even when DecalId / asset-type mismatches are found;
	-- reserve `ok = false` strictly for real runtime / path / transport errors.
	return {
		ok = true,
		clean = remainingErrors == 0,
		hasMismatches = remainingErrors > 0,
		scannedInstances = scannedInstances,
		scannedReferences = #refs,
		uniqueAssetCount = #uniqueIds,
		decalCount = decalCount,
		mismatchCount = mismatchCount,
		inaccessibleCount = inaccessibleCount,
		fixedCount = fixedCount,
		fixFailedCount = fixFailedCount,
		remainingErrors = remainingErrors,
		issues = issues,
		resolvedImages = resolvedImages,
		resolvedIds = if #resolvedIds > 0 then resolvedIds else nil,
	}
end

local function normalizeAssetUrl(raw: any): string?
	if type(raw) == "number" and raw > 0 then
		return "rbxassetid://" .. tostring(math.floor(raw))
	end
	if type(raw) ~= "string" then
		return nil
	end
	local trimmed = string.match(raw, "^%s*(.-)%s*$") or ""
	if trimmed == "" then
		return nil
	end
	if string.find(trimmed, "://", 1, true) then
		return trimmed
	end
	local digits = string.match(trimmed, "^(%d+)$")
	if digits then
		return "rbxassetid://" .. digits
	end
	return trimmed
end

local function parseVec3Table(raw: any): Vector3?
	if type(raw) ~= "table" then
		return nil
	end
	local x = tonumber(raw[1] or raw.x or raw.X)
	local y = tonumber(raw[2] or raw.y or raw.Y)
	local z = tonumber(raw[3] or raw.z or raw.Z)
	if x and y and z then
		return Vector3.new(x, y, z)
	end
	return nil
end

local function resolveEnumItem(enumGroup: any, raw: any, defaultItem: any): any
	if type(raw) ~= "string" or raw == "" then
		return defaultItem
	end
	local ok, item = pcall(function()
		return enumGroup[raw]
	end)
	if ok and item ~= nil then
		return item
	end
	return defaultItem
end

local function computeWorldAabbFromCFrameAndSize(cf: CFrame, sz: Vector3): (Vector3, Vector3)
	local _, _, _, r00, r01, r02, r10, r11, r12, r20, r21, r22 = cf:GetComponents()
	local hx = sz.X * 0.5
	local hy = sz.Y * 0.5
	local hz = sz.Z * 0.5
	local ex = math.abs(r00) * hx + math.abs(r01) * hy + math.abs(r02) * hz
	local ey = math.abs(r10) * hx + math.abs(r11) * hy + math.abs(r12) * hz
	local ez = math.abs(r20) * hx + math.abs(r21) * hy + math.abs(r22) * hz
	local pos = cf.Position
	return Vector3.new(pos.X - ex, pos.Y - ey, pos.Z - ez), Vector3.new(pos.X + ex, pos.Y + ey, pos.Z + ez)
end

local function computeInstanceWorldAabb(inst: Instance): (Vector3?, Vector3?)
	if inst:IsA("BasePart") then
		return computeWorldAabbFromCFrameAndSize(inst.CFrame, inst.Size)
	end
	if inst:IsA("Model") then
		local ok, cf, sz = pcall(function()
			return inst:GetBoundingBox()
		end)
		if ok and typeof(cf) == "CFrame" and typeof(sz) == "Vector3" and sz.Magnitude > 0.001 then
			return computeWorldAabbFromCFrameAndSize(cf, sz)
		end
	end
	local minX, minY, minZ = math.huge, math.huge, math.huge
	local maxX, maxY, maxZ = -math.huge, -math.huge, -math.huge
	local found = false
	for _, desc in inst:GetDescendants() do
		if desc:IsA("BasePart") and not desc:IsA("Terrain") then
			local bMin, bMax = computeWorldAabbFromCFrameAndSize(desc.CFrame, desc.Size)
			if bMin.X < minX then minX = bMin.X end
			if bMin.Y < minY then minY = bMin.Y end
			if bMin.Z < minZ then minZ = bMin.Z end
			if bMax.X > maxX then maxX = bMax.X end
			if bMax.Y > maxY then maxY = bMax.Y end
			if bMax.Z > maxZ then maxZ = bMax.Z end
			found = true
		end
	end
	if not found then
		return nil, nil
	end
	return Vector3.new(minX, minY, minZ), Vector3.new(maxX, maxY, maxZ)
end

local function createMeshPartNative(
	meshUrl: string,
	collisionFidelity: Enum.CollisionFidelity,
	renderFidelity: Enum.RenderFidelity
): (MeshPart?, string?)
	local contentGlobal = (getfenv(0) :: any).Content
	if contentGlobal and type(contentGlobal.fromUri) == "function" then
		local ok, res = pcall(function()
			return (AssetService :: any):CreateMeshPartAsync(contentGlobal.fromUri(meshUrl), {
				CollisionFidelity = collisionFidelity,
				RenderFidelity = renderFidelity,
			})
		end)
		if ok and typeof(res) == "Instance" and res:IsA("MeshPart") then
			return res, nil
		end
	end

	local okIns, insRes = pcall(function()
		return (InsertService :: any):CreateMeshPartAsync(meshUrl, collisionFidelity, renderFidelity)
	end)
	if okIns and typeof(insRes) == "Instance" and insRes:IsA("MeshPart") then
		return insRes, nil
	end

	return nil, "CreateMeshPartAsync failed for " .. meshUrl .. ": " .. tostring(insRes)
end

local function buildAlignedRotationCFrame(normal: Vector3, rot: Vector3?): CFrame
	local up = if normal.Magnitude > 1e-4 then normal.Unit else Vector3.yAxis
	local yawRad = if rot then math.rad(rot.Y) else 0
	local desiredLook = Vector3.new(-math.sin(yawRad), 0, -math.cos(yawRad))
	local look = desiredLook - up * desiredLook:Dot(up)
	if look.Magnitude < 1e-4 then
		local fallback = if math.abs(up.X) < 0.9 then Vector3.xAxis else Vector3.zAxis
		look = fallback - up * fallback:Dot(up)
	end
	look = look.Unit
	local right = look:Cross(up).Unit
	local cf = CFrame.fromMatrix(Vector3.zero, right, up, -look)
	if rot and (rot.X ~= 0 or rot.Z ~= 0) then
		cf = cf * CFrame.Angles(math.rad(rot.X), 0, math.rad(rot.Z))
	end
	return cf
end

-- Native builtin #1: polaris_install_mesh (zero loadstring).
-- Creates MeshPart via CreateMeshPartAsync + clones a single SurfaceAppearance template (anti-429).
-- Supports snapToGround raycasting against Terrain & ground parts, embedDepth, maxSlopeDeg,
-- alignToNormal, and automatic task.wait() batch yielding every ~25 placements.
function StudioQuery.installMesh(data: any, withUndo: boolean?): { [string]: any }
	local meshUrl = normalizeAssetUrl(data.meshId)
	if not meshUrl then
		return { ok = false, error = "Missing or invalid 'meshId'" }
	end

	local parentPath = if type(data.parent) == "string" and data.parent ~= "" then data.parent else "Workspace"
	local parentInst, lastValid, suggestions = StudioQuery.resolvePathDetailed(parentPath)
	if not parentInst then
		return notFoundPayload(parentPath, lastValid, suggestions)
	end

	local collisionFidelity = resolveEnumItem(
		Enum.CollisionFidelity,
		data.collisionFidelity,
		Enum.CollisionFidelity.Default
	)
	local renderFidelity = resolveEnumItem(
		Enum.RenderFidelity,
		data.renderFidelity,
		Enum.RenderFidelity.Automatic
	)

	-- Prepare SurfaceAppearance template ONCE before any cloning (prevents HTTP 429 storms)
	local saTemplate: SurfaceAppearance? = nil
	local templatePath: string? = nil

	if type(data.surfaceAppearanceTemplate) == "string" and data.surfaceAppearanceTemplate ~= "" then
		local tmpl, tLast, tSugg = StudioQuery.resolvePathDetailed(data.surfaceAppearanceTemplate)
		if not tmpl then
			return notFoundPayload(data.surfaceAppearanceTemplate, tLast, tSugg)
		end
		if tmpl:IsA("SurfaceAppearance") then
			saTemplate = tmpl
		else
			saTemplate = tmpl:FindFirstChildOfClass("SurfaceAppearance")
		end
		if not saTemplate then
			return {
				ok = false,
				error = "No SurfaceAppearance found at template path " .. data.surfaceAppearanceTemplate,
			}
		end
		templatePath = saTemplate:GetFullName()
	elseif type(data.pbr) == "table" then
		local pbr = data.pbr
		local cm = normalizeAssetUrl(pbr.colorMap)
		local nm = normalizeAssetUrl(pbr.normalMap)
		local rm = normalizeAssetUrl(pbr.roughnessMap)
		local mm = normalizeAssetUrl(pbr.metalnessMap)
		local am = if type(pbr.alphaMode) == "string" then pbr.alphaMode else "Overlay"
		if cm or nm or rm or mm then
			local folder = ReplicatedStorage:FindFirstChild("_PolarisPbrTemplates")
			if not folder then
				local f = Instance.new("Folder")
				f.Name = "_PolarisPbrTemplates"
				f.Parent = ReplicatedStorage
				folder = f
			end
			local key = table.concat({ cm or "", nm or "", rm or "", mm or "", am }, "|")
			local existing: SurfaceAppearance? = nil
			if folder then
				for _, child in folder:GetChildren() do
					if child:IsA("SurfaceAppearance") and child:GetAttribute("_PolarisPbrKey") == key then
						existing = child
						break
					end
				end
			end
			if existing then
				saTemplate = existing
				templatePath = existing:GetFullName()
			else
				local created = Instance.new("SurfaceAppearance")
				created.Name = if type(data.name) == "string" and data.name ~= ""
					then data.name .. "_PBR"
					else "PBR_Template"
				if cm then writeAssetPropString(created, "ColorMap", cm) end
				if nm then writeAssetPropString(created, "NormalMap", nm) end
				if rm then writeAssetPropString(created, "RoughnessMap", rm) end
				if mm then writeAssetPropString(created, "MetalnessMap", mm) end
				local alphaEnum = resolveEnumItem(Enum.AlphaMode, am, Enum.AlphaMode.Overlay)
				pcall(function()
					created.AlphaMode = alphaEnum
				end)
				created:SetAttribute("_PolarisPbrKey", key)
				if folder then
					created.Parent = folder
				end
				saTemplate = created
				templatePath = created:GetFullName()
			end
		end
	end

	-- Create the base MeshPart ONCE (outside any placement loop)
	local baseMesh, createErr = createMeshPartNative(meshUrl, collisionFidelity, renderFidelity)
	if not baseMesh then
		return { ok = false, error = createErr or "Failed to create MeshPart" }
	end

	local baseMeshSize = baseMesh.Size
	local defaultAnchored = if type(data.anchored) == "boolean" then data.anchored else true
	local defaultCanCollide = if type(data.canCollide) == "boolean" then data.canCollide else true
	local replace = data.replace == true

	local defaultSnap = data.snapToGround == true
	local defaultEmbed = tonumber(data.embedDepth) or 0
	local defaultMaxSlope: number? = tonumber(data.maxSlopeDeg)
	local defaultAlignNormal = data.alignToNormal == true
	local rayStartYOverride: number? = tonumber(data.rayStartY)
	local rayLength = math.clamp(tonumber(data.rayLength) or 1500, 10, 10000)
	local yieldEvery = math.clamp(math.floor(tonumber(data.yieldEvery) or 25), 5, 200)

	local rayParams = RaycastParams.new()
	rayParams.IgnoreWater = if type(data.ignoreWater) == "boolean" then data.ignoreWater else true
	pcall(function()
		rayParams.RespectCanCollide = if type(data.respectCanCollide) == "boolean" then data.respectCanCollide else true
	end)

	local useIncludeGround = false
	local excludedInstances: { Instance } = {}
	if type(data.groundPaths) == "table" and #data.groundPaths > 0 then
		local included: { Instance } = {}
		for _, gp in data.groundPaths do
			if type(gp) == "string" and gp ~= "" then
				local inst = StudioQuery.resolvePath(gp)
				if inst then
					table.insert(included, inst)
				end
			end
		end
		if #included > 0 then
			useIncludeGround = true
			rayParams.FilterType = Enum.RaycastFilterType.Include
			rayParams.FilterDescendantsInstances = included
		end
	end
	if not useIncludeGround then
		rayParams.FilterType = Enum.RaycastFilterType.Exclude
		if type(data.ignorePaths) == "table" then
			for _, ip in data.ignorePaths do
				if type(ip) == "string" and ip ~= "" then
					local inst = StudioQuery.resolvePath(ip)
					if inst then
						table.insert(excludedInstances, inst)
					end
				end
			end
		end
		if #excludedInstances > 0 then
			rayParams.FilterDescendantsInstances = excludedInstances
		end
	end

	local placements: { { [string]: any } } = {}
	if type(data.placements) == "table" and #data.placements > 0 then
		for _, p in data.placements do
			if type(p) == "table" then
				table.insert(placements, p)
			end
		end
	else
		table.insert(placements, {
			name = data.name,
			position = data.position,
			rotation = data.rotation,
			size = data.size,
			scale = data.scale,
			anchored = data.anchored,
			canCollide = data.canCollide,
			snapToGround = data.snapToGround,
			embedDepth = data.embedDepth,
			maxSlopeDeg = data.maxSlopeDeg,
			alignToNormal = data.alignToNormal,
		})
	end

	local installed: { { [string]: any } } = {}
	local skipped: { { [string]: any } } = {}
	local skippedTotal = 0
	local usedBaseMesh = false

	local function recordSkipped(entry: { [string]: any })
		skippedTotal += 1
		if #skipped < 100 then
			table.insert(skipped, entry)
		end
	end

	local function applyInstall()
		for idx, item in placements do
			-- Auto-yield every ~25 placements in large batches so Studio's main thread never freezes
			if #placements > yieldEvery and idx > 1 and (idx - 1) % yieldEvery == 0 then
				task.wait()
			end

			local targetName = if type(item.name) == "string" and item.name ~= ""
				then item.name
				elseif type(data.name) == "string" and data.name ~= "" then (if #placements > 1
					then `{data.name}_{idx}`
					else data.name)
				else baseMesh.Name

			local targetSize = parseVec3Table(item.size or data.size)
			local finalSize = baseMeshSize
			if targetSize then
				finalSize = targetSize
			elseif type(item.scale or data.scale) == "number" then
				local sc = tonumber(item.scale or data.scale) :: number
				if sc > 0 then
					finalSize = baseMeshSize * sc
				end
			end

			local pos = parseVec3Table(item.position or data.position) or Vector3.new(0, 0, 0)
			local rot = parseVec3Table(item.rotation or data.rotation)
			local snap = if type(item.snapToGround) == "boolean" then item.snapToGround else defaultSnap
			local embed = if type(item.embedDepth) == "number" then item.embedDepth else defaultEmbed
			local maxSlope: number? = if type(item.maxSlopeDeg) == "number" then item.maxSlopeDeg else defaultMaxSlope
			local alignNormal = if type(item.alignToNormal) == "boolean" then item.alignToNormal else defaultAlignNormal

			local rotCFrame: CFrame
			local finalPos = pos
			local snapped = false
			local groundY: number? = nil
			local slopeDegVal: number? = nil
			local groundMaterial: string? = nil

			if snap then
				local startY = rayStartYOverride or math.max(pos.Y + 250, 500)
				local hit = workspace:Raycast(Vector3.new(pos.X, startY, pos.Z), Vector3.new(0, -rayLength, 0), rayParams)
				if not hit then
					recordSkipped({
						index = idx,
						name = targetName,
						reason = "no_ground_hit",
						position = { x = round2(pos.X), y = round2(pos.Y), z = round2(pos.Z) },
					})
					continue
				end

				local normalUnit = if hit.Normal.Magnitude > 1e-4 then hit.Normal.Unit else Vector3.yAxis
				local slopeDeg = math.deg(math.acos(math.clamp(normalUnit:Dot(Vector3.yAxis), -1, 1)))
				if maxSlope ~= nil and slopeDeg > maxSlope then
					recordSkipped({
						index = idx,
						name = targetName,
						reason = "slope_exceeded",
						slopeDeg = round2(slopeDeg),
						maxSlopeDeg = round2(maxSlope),
						groundMaterial = hit.Material.Name,
						position = { x = round2(hit.Position.X), y = round2(hit.Position.Y), z = round2(hit.Position.Z) },
					})
					continue
				end

				if alignNormal then
					rotCFrame = buildAlignedRotationCFrame(normalUnit, rot)
				elseif rot then
					rotCFrame = CFrame.Angles(math.rad(rot.X), math.rad(rot.Y), math.rad(rot.Z))
				else
					rotCFrame = CFrame.identity
				end

				-- Seat the exact lowest point of the rotated world bounding box at groundY - embedDepth
				local bMin, _ = computeWorldAabbFromCFrameAndSize(rotCFrame, finalSize)
				finalPos = Vector3.new(hit.Position.X, hit.Position.Y - bMin.Y - embed, hit.Position.Z)
				snapped = true
				groundY = round2(hit.Position.Y)
				slopeDegVal = round2(slopeDeg)
				groundMaterial = hit.Material.Name
			else
				if rot then
					rotCFrame = CFrame.Angles(math.rad(rot.X), math.rad(rot.Y), math.rad(rot.Z))
				else
					rotCFrame = CFrame.identity
				end
			end

			if replace then
				local old = parentInst:FindFirstChild(targetName)
				if old then
					pcall(function()
						old:Destroy()
					end)
				end
			end

			local mesh: MeshPart
			if not usedBaseMesh then
				usedBaseMesh = true
				mesh = baseMesh
			else
				mesh = baseMesh:Clone()
			end

			mesh.Name = targetName
			mesh.Anchored = if type(item.anchored) == "boolean" then item.anchored else defaultAnchored
			mesh.CanCollide = if type(item.canCollide) == "boolean" then item.canCollide else defaultCanCollide
			mesh.Size = finalSize
			mesh.CFrame = CFrame.new(finalPos) * rotCFrame

			local hasSa = false
			if saTemplate then
				-- Remove any embedded SurfaceAppearance before attaching cloned template
				for _, ch in mesh:GetChildren() do
					if ch:IsA("SurfaceAppearance") then
						ch:Destroy()
					end
				end
				local clonedSa = saTemplate:Clone()
				clonedSa.Parent = mesh
				hasSa = true
			end

			mesh.Parent = parentInst

			-- Exclude newly placed meshes from subsequent ground raycasts so batch trees never stack on canopies
			if not useIncludeGround and snap then
				local added = pcall(function()
					rayParams:AddToFilter(mesh)
				end)
				if not added then
					table.insert(excludedInstances, mesh)
					rayParams.FilterDescendantsInstances = excludedInstances
				end
			end

			local entry: { [string]: any } = {
				name = mesh.Name,
				path = mesh:GetFullName(),
				size = { x = round2(mesh.Size.X), y = round2(mesh.Size.Y), z = round2(mesh.Size.Z) },
				position = { x = round2(mesh.Position.X), y = round2(mesh.Position.Y), z = round2(mesh.Position.Z) },
				hasSurfaceAppearance = hasSa,
			}
			if snapped then
				entry.snapped = true
				entry.groundY = groundY
				entry.slopeDeg = slopeDegVal
				entry.groundMaterial = groundMaterial
			end
			table.insert(installed, entry)
		end

		if not usedBaseMesh then
			pcall(function()
				baseMesh:Destroy()
			end)
		end
	end

	if withUndo ~= false and not RunService:IsRunning() then
		recording.run("Polaris: Install Mesh", applyInstall, false)
	else
		applyInstall()
	end

	local out: { [string]: any } = {
		ok = true,
		meshId = meshUrl,
		parent = parentInst:GetFullName(),
		installedCount = #installed,
		skippedCount = skippedTotal,
		snapToGround = defaultSnap,
		templatePath = templatePath,
		instances = installed,
	}
	if skippedTotal > 0 then
		out.skipped = skipped
		if skippedTotal > #skipped then
			out.skippedTruncated = skippedTotal - #skipped
		end
	end
	return out
end

-- Native builtin #2: polaris_raycast_audit (top-down zenithal grid raycast, zero loadstring).
function StudioQuery.raycastAudit(data: any): { [string]: any }
	local minX = tonumber(data.minX)
	local maxX = tonumber(data.maxX)
	local minZ = tonumber(data.minZ)
	local maxZ = tonumber(data.maxZ)
	local startY = tonumber(data.startY)
	local rayLength = tonumber(data.rayLength)

	local targetInst: Instance? = nil
	if type(data.path) == "string" and data.path ~= "" then
		local inst, lastValid, suggestions = StudioQuery.resolvePathDetailed(data.path)
		if not inst then
			return notFoundPayload(data.path, lastValid, suggestions)
		end
		targetInst = inst
	elseif not (minX and maxX and minZ and maxZ) then
		targetInst = workspace:FindFirstChild("Map") or workspace
	end

	if targetInst and not (minX and maxX and minZ and maxZ) then
		local bMin, bMax = computeInstanceWorldAabb(targetInst)
		if not bMin or not bMax then
			return {
				ok = false,
				error = "Could not compute bounding box for " .. targetInst:GetFullName() .. " (no BaseParts found)",
			}
		end
		minX = minX or bMin.X
		maxX = maxX or bMax.X
		minZ = minZ or bMin.Z
		maxZ = maxZ or bMax.Z
		startY = startY or (bMax.Y + 50)
		rayLength = rayLength or math.max(200, (bMax.Y - bMin.Y) + 150)
	end

	local x0 = minX or -100
	local x1 = maxX or 100
	local z0 = minZ or -100
	local z1 = maxZ or 100
	if x1 < x0 then x0, x1 = x1, x0 end
	if z1 < z0 then z0, z1 = z1, z0 end

	local yStart = startY or 200
	local rLen = math.clamp(rayLength or 500, 10, 5000)
	local maxSamples = math.clamp(tonumber(data.maxSamples) or 400, 16, 2500)

	local spanX = math.max(1, x1 - x0)
	local spanZ = math.max(1, z1 - z0)
	local step = tonumber(data.step)
	if not step or step <= 0 then
		local area = spanX * spanZ
		step = math.max(2, math.sqrt(area / maxSamples))
	else
		local estCols = math.floor(spanX / step) + 1
		local estRows = math.floor(spanZ / step) + 1
		if estCols * estRows > maxSamples then
			step = math.sqrt((spanX * spanZ) / maxSamples)
		end
	end

	local params = RaycastParams.new()
	params.IgnoreWater = data.ignoreWater == true
	if type(data.filterPath) == "string" and data.filterPath ~= "" then
		local fInst = StudioQuery.resolvePath(data.filterPath)
		if fInst then
			params.FilterType = Enum.RaycastFilterType.Include
			params.FilterDescendantsInstances = { fInst }
		end
	elseif type(data.ignorePaths) == "table" and #data.ignorePaths > 0 then
		local ignored: { Instance } = {}
		for _, p in data.ignorePaths do
			if type(p) == "string" then
				local ig = StudioQuery.resolvePath(p)
				if ig then
					table.insert(ignored, ig)
				end
			end
		end
		if #ignored > 0 then
			params.FilterType = Enum.RaycastFilterType.Exclude
			params.FilterDescendantsInstances = ignored
		end
	end

	local totalRays = 0
	local hitCount = 0
	local missCount = 0
	local minHitY = math.huge
	local maxHitY = -math.huge
	local sumHitY = 0
	local holes: { { x: number, z: number } } = {}
	local hitCounts: { [string]: { name: string, path: string, material: string, count: number } } = {}

	local dir = Vector3.new(0, -rLen, 0)
	local x = x0
	while x <= x1 + 0.001 do
		local z = z0
		while z <= z1 + 0.001 do
			totalRays += 1
			if totalRays % 250 == 0 then
				task.wait()
			end
			local hit = workspace:Raycast(Vector3.new(x, yStart, z), dir, params)
			if hit then
				hitCount += 1
				local hy = hit.Position.Y
				if hy < minHitY then minHitY = hy end
				if hy > maxHitY then maxHitY = hy end
				sumHitY += hy
				local inst = hit.Instance
				local key = inst:GetFullName() .. "|" .. hit.Material.Name
				local bucket = hitCounts[key]
				if bucket then
					bucket.count += 1
				else
					hitCounts[key] = {
						name = inst.Name,
						path = inst:GetFullName(),
						material = hit.Material.Name,
						count = 1,
					}
				end
			else
				missCount += 1
				if #holes < 40 then
					table.insert(holes, { x = round2(x), z = round2(z) })
				end
			end
			if totalRays >= maxSamples then
				break
			end
			z += step
		end
		if totalRays >= maxSamples then
			break
		end
		x += step
	end

	local topHits: { { name: string, path: string, material: string, count: number } } = {}
	for _, entry in hitCounts do
		table.insert(topHits, entry)
	end
	table.sort(topHits, function(a, b)
		return a.count > b.count
	end)
	if #topHits > 20 then
		local trimmed = {}
		for i = 1, 20 do
			trimmed[i] = topHits[i]
		end
		topHits = trimmed
	end

	return {
		ok = true,
		bounds = {
			minX = round2(x0),
			maxX = round2(x1),
			minZ = round2(z0),
			maxZ = round2(z1),
			startY = round2(yStart),
			rayLength = round2(rLen),
		},
		step = round2(step),
		totalRays = totalRays,
		hitCount = hitCount,
		missCount = missCount,
		hitRatio = if totalRays > 0 then round2(hitCount / totalRays) else 0,
		minHitY = if hitCount > 0 then round2(minHitY) else nil,
		maxHitY = if hitCount > 0 then round2(maxHitY) else nil,
		avgHitY = if hitCount > 0 then round2(sumHitY / hitCount) else nil,
		holes = holes,
		topHits = topHits,
	}
end

-- Native builtin #3: polaris_aabb_overlap (spatial AABB collision check for buildings/props, zero loadstring).
function StudioQuery.aabbOverlap(data: any): { [string]: any }
	local pathStr = if type(data.path) == "string" and data.path ~= ""
		then data.path
		elseif workspace:FindFirstChild("Map") then "Workspace.Map"
		else "Workspace"
	local rootInst, lastValid, suggestions = StudioQuery.resolvePathDetailed(pathStr)
	if not rootInst then
		return notFoundPayload(pathStr, lastValid, suggestions)
	end

	local mode = if type(data.mode) == "string" and string.lower(data.mode) == "parts" then "parts" else "children"
	local minOverlap = math.max(0.01, tonumber(data.minOverlap) or 0.15)
	local maxPairs = math.clamp(tonumber(data.maxPairs) or 50, 1, 200)

	local ignoreSet: { string } = {}
	if type(data.ignoreNames) == "table" then
		for _, n in data.ignoreNames do
			if type(n) == "string" and n ~= "" then
				table.insert(ignoreSet, string.lower(n))
			end
		end
	end

	local function isIgnoredName(name: string): boolean
		local low = string.lower(name)
		for _, pat in ignoreSet do
			if string.find(low, pat, 1, true) ~= nil then
				return true
			end
		end
		return false
	end

	type AabbEntry = {
		inst: Instance,
		path: string,
		minV: Vector3,
		maxV: Vector3,
	}

	local entries: { AabbEntry } = {}
	local candidates: { Instance } = {}

	if mode == "parts" then
		for _, desc in rootInst:GetDescendants() do
			if desc:IsA("BasePart") and not desc:IsA("Terrain") then
				if not isIgnoredName(desc.Name) then
					table.insert(candidates, desc)
				end
			end
		end
	else
		for _, child in rootInst:GetChildren() do
			if not child:IsA("Terrain") and not child:IsA("Camera") and not child:IsA("Script") and not child:IsA("ModuleScript") then
				if not isIgnoredName(child.Name) then
					table.insert(candidates, child)
				end
			end
		end
	end

	for idx, inst in candidates do
		if idx % 300 == 0 then
			task.wait()
		end
		local bMin, bMax = computeInstanceWorldAabb(inst)
		if bMin and bMax then
			table.insert(entries, {
				inst = inst,
				path = inst:GetFullName(),
				minV = bMin,
				maxV = bMax,
			})
		end
	end

	local overlaps: { { [string]: any } } = {}
	local totalOverlaps = 0
	local truncated = false
	local n = #entries

	for i = 1, n do
		local a = entries[i]
		if i % 60 == 0 then
			task.wait()
		end
		for j = i + 1, n do
			local b = entries[j]
			if not isAncestorOrDescendant(a.inst, b.inst) then
				local ox = math.min(a.maxV.X, b.maxV.X) - math.max(a.minV.X, b.minV.X)
				if ox >= minOverlap then
					local oy = math.min(a.maxV.Y, b.maxV.Y) - math.max(a.minV.Y, b.minV.Y)
					if oy >= minOverlap then
						local oz = math.min(a.maxV.Z, b.maxV.Z) - math.max(a.minV.Z, b.minV.Z)
						if oz >= minOverlap then
							totalOverlaps += 1
							local minPen = math.min(ox, oy, oz)
							local vol = ox * oy * oz
							if #overlaps < maxPairs then
								table.insert(overlaps, {
									a = a.path,
									b = b.path,
									overlap = { x = round2(ox), y = round2(oy), z = round2(oz) },
									minPenetration = round2(minPen),
									volume = round2(vol),
								})
							else
								truncated = true
							end
						end
					end
				end
			end
		end
	end

	table.sort(overlaps, function(p, q)
		if p.minPenetration ~= q.minPenetration then
			return p.minPenetration > q.minPenetration
		end
		return p.volume > q.volume
	end)

	return {
		ok = true,
		clean = totalOverlaps == 0,
		path = rootInst:GetFullName(),
		mode = mode,
		minOverlap = minOverlap,
		checkedCount = n,
		overlapCount = totalOverlaps,
		truncated = truncated,
		overlaps = overlaps,
	}
end

-- Verified cinematic lighting presets for Front-Page Roblox maps
local LIGHTING_PRESETS: { [string]: { [string]: any } } = {
	sunny_cartoon = {
		lighting = {
			technology = "Future",
			clockTime = 14.2,
			geographicLatitude = 36,
			brightness = 2.6,
			ambient = { 115, 132, 155 },
			outdoorAmbient = { 140, 158, 178 },
			colorShiftTop = { 255, 248, 228 },
			colorShiftBottom = { 105, 135, 170 },
			shadowSoftness = 0.25,
			globalShadows = true,
			environmentDiffuseScale = 0.85,
			environmentSpecularScale = 0.9,
			exposureCompensation = 0.1,
		},
		atmosphere = {
			density = 0.26,
			offset = 0.25,
			color = { 199, 224, 255 },
			decay = { 106, 155, 215 },
			glare = 0.18,
			haze = 1.2,
		},
		bloom = {
			enabled = true,
			intensity = 0.35,
			size = 20,
			threshold = 1.4,
		},
		sunRays = {
			enabled = true,
			intensity = 0.08,
			spread = 0.55,
		},
		colorCorrection = {
			enabled = true,
			brightness = 0.03,
			contrast = 0.08,
			saturation = 0.18,
			tintColor = { 255, 252, 245 },
		},
		sky = {
			celestialBodiesShown = true,
			sunAngularSize = 18,
			moonAngularSize = 11,
			starCount = 1500,
		},
	},
	cozy_golden = {
		lighting = {
			technology = "Future",
			clockTime = 17.35,
			geographicLatitude = 32,
			brightness = 2.2,
			ambient = { 105, 86, 98 },
			outdoorAmbient = { 148, 118, 108 },
			colorShiftTop = { 255, 198, 135 },
			colorShiftBottom = { 88, 72, 102 },
			shadowSoftness = 0.35,
			globalShadows = true,
			environmentDiffuseScale = 0.75,
			environmentSpecularScale = 0.85,
			exposureCompensation = 0.05,
		},
		atmosphere = {
			density = 0.34,
			offset = 0.18,
			color = { 255, 198, 148 },
			decay = { 175, 98, 78 },
			glare = 0.45,
			haze = 2.1,
		},
		bloom = {
			enabled = true,
			intensity = 0.55,
			size = 26,
			threshold = 1.15,
		},
		sunRays = {
			enabled = true,
			intensity = 0.16,
			spread = 0.7,
		},
		colorCorrection = {
			enabled = true,
			brightness = 0.02,
			contrast = 0.1,
			saturation = 0.12,
			tintColor = { 255, 242, 224 },
		},
		sky = {
			celestialBodiesShown = true,
			sunAngularSize = 24,
			moonAngularSize = 11,
			starCount = 2000,
		},
	},
	backrooms_fluorescent = {
		lighting = {
			technology = "Future",
			clockTime = 0.0,
			geographicLatitude = 41,
			brightness = 0.45,
			ambient = { 78, 76, 54 },
			outdoorAmbient = { 38, 38, 30 },
			colorShiftTop = { 225, 222, 165 },
			colorShiftBottom = { 45, 44, 32 },
			shadowSoftness = 0.42,
			globalShadows = true,
			environmentDiffuseScale = 0.35,
			environmentSpecularScale = 0.3,
			exposureCompensation = -0.15,
		},
		atmosphere = {
			density = 0.48,
			offset = 0.0,
			color = { 148, 145, 102 },
			decay = { 72, 70, 48 },
			glare = 0.0,
			haze = 3.2,
		},
		bloom = {
			enabled = true,
			intensity = 0.65,
			size = 28,
			threshold = 0.95,
		},
		sunRays = {
			enabled = false,
			intensity = 0.0,
			spread = 0.3,
		},
		colorCorrection = {
			enabled = true,
			brightness = -0.04,
			contrast = 0.14,
			saturation = -0.22,
			tintColor = { 246, 248, 214 },
		},
		sky = {
			celestialBodiesShown = false,
			sunAngularSize = 0,
			moonAngularSize = 0,
			starCount = 0,
		},
	},
	fantasy_mist = {
		lighting = {
			technology = "Future",
			clockTime = 8.4,
			geographicLatitude = 45,
			brightness = 1.9,
			ambient = { 86, 106, 126 },
			outdoorAmbient = { 108, 128, 148 },
			colorShiftTop = { 218, 242, 255 },
			colorShiftBottom = { 74, 88, 118 },
			shadowSoftness = 0.45,
			globalShadows = true,
			environmentDiffuseScale = 0.75,
			environmentSpecularScale = 0.7,
			exposureCompensation = 0.05,
		},
		atmosphere = {
			density = 0.42,
			offset = 0.1,
			color = { 172, 214, 224 },
			decay = { 94, 112, 152 },
			glare = 0.3,
			haze = 2.6,
		},
		bloom = {
			enabled = true,
			intensity = 0.6,
			size = 28,
			threshold = 1.05,
		},
		sunRays = {
			enabled = true,
			intensity = 0.14,
			spread = 0.65,
		},
		colorCorrection = {
			enabled = true,
			brightness = 0.0,
			contrast = 0.08,
			saturation = 0.08,
			tintColor = { 235, 248, 255 },
		},
		sky = {
			celestialBodiesShown = true,
			sunAngularSize = 16,
			moonAngularSize = 14,
			starCount = 2500,
		},
	},
	night_neon = {
		lighting = {
			technology = "Future",
			clockTime = 22.5,
			geographicLatitude = 35,
			brightness = 0.85,
			ambient = { 36, 42, 68 },
			outdoorAmbient = { 48, 56, 88 },
			colorShiftTop = { 110, 140, 220 },
			colorShiftBottom = { 52, 32, 74 },
			shadowSoftness = 0.3,
			globalShadows = true,
			environmentDiffuseScale = 0.45,
			environmentSpecularScale = 0.95,
			exposureCompensation = 0.1,
		},
		atmosphere = {
			density = 0.36,
			offset = 0.05,
			color = { 48, 62, 108 },
			decay = { 24, 26, 52 },
			glare = 0.1,
			haze = 2.2,
		},
		bloom = {
			enabled = true,
			intensity = 0.85,
			size = 30,
			threshold = 0.95,
		},
		sunRays = {
			enabled = false,
			intensity = 0.0,
			spread = 0.4,
		},
		colorCorrection = {
			enabled = true,
			brightness = 0.0,
			contrast = 0.15,
			saturation = 0.2,
			tintColor = { 235, 240, 255 },
		},
		sky = {
			celestialBodiesShown = true,
			sunAngularSize = 11,
			moonAngularSize = 16,
			starCount = 4000,
		},
	},
}

local function mergeSection(base: any, override: any): any
	if override == false then
		return false
	end
	if type(base) ~= "table" and type(override) ~= "table" then
		return nil
	end
	local merged: { [string]: any } = {}
	if type(base) == "table" then
		for k, v in pairs(base) do
			merged[k] = v
		end
	end
	if type(override) == "table" then
		for k, v in pairs(override) do
			merged[k] = v
		end
	end
	return merged
end

local function pickKey(tbl: { [string]: any }, k1: string, k2: string?): any
	local v = tbl[k1]
	if v ~= nil then
		return v
	end
	if k2 then
		return tbl[k2]
	end
	return nil
end

local function ensureLightingEffect(className: string, defaultName: string, clearDuplicates: boolean): Instance
	local existing: Instance? = nil
	for _, child in Lighting:GetChildren() do
		if child.ClassName == className then
			if not existing then
				existing = child
			elseif clearDuplicates then
				pcall(function()
					child:Destroy()
				end)
			end
		end
	end
	if existing then
		return existing
	end
	local created = Instance.new(className)
	created.Name = defaultName
	created.Parent = Lighting
	return created
end

-- Native builtin #4: polaris_apply_lighting (atomic cinematic lighting + post-effects, zero loadstring).
function StudioQuery.applyLighting(data: any, withUndo: boolean?): { [string]: any }
	local presetKey: string? = nil
	local presetSpec: { [string]: any }? = nil
	if type(data.preset) == "string" and data.preset ~= "" then
		local normalized = string.gsub(string.lower(data.preset), "%-", "_")
		presetSpec = LIGHTING_PRESETS[normalized]
		if not presetSpec then
			return {
				ok = false,
				error = `Unknown lighting preset '{data.preset}'. Valid presets: sunny_cartoon, cozy_golden, backrooms_fluorescent, fantasy_mist, night_neon`,
			}
		end
		presetKey = normalized
	end

	local lightCfg = mergeSection(if presetSpec then presetSpec.lighting else nil, data.lighting)
	local atmoCfg = mergeSection(if presetSpec then presetSpec.atmosphere else nil, data.atmosphere)
	local bloomCfg = mergeSection(if presetSpec then presetSpec.bloom else nil, data.bloom)
	local raysCfg = mergeSection(if presetSpec then presetSpec.sunRays else nil, data.sunRays)
	local ccCfg = mergeSection(if presetSpec then presetSpec.colorCorrection else nil, data.colorCorrection)
	local skyCfg = mergeSection(if presetSpec then presetSpec.sky else nil, data.sky)

	if lightCfg == nil and atmoCfg == nil and bloomCfg == nil and raysCfg == nil and ccCfg == nil and skyCfg == nil then
		return {
			ok = false,
			error = "Provide a 'preset' (sunny_cartoon, cozy_golden, backrooms_fluorescent, fantasy_mist, night_neon) or at least one custom section (lighting, atmosphere, bloom, sunRays, colorCorrection, sky)",
		}
	end

	local clearDuplicates = data.clearExistingEffects == true
	local warnings: { string } = {}
	local appliedEffects: { string } = {}

	local function setPropSafe(inst: Instance, prop: string, val: any)
		local ok, err = pcall(function()
			(inst :: any)[prop] = val
		end)
		if not ok then
			table.insert(warnings, `{inst.ClassName}.{prop}: {tostring(err)}`)
		end
	end

	local function applyAll()
		if type(lightCfg) == "table" then
			local techRaw = pickKey(lightCfg, "technology", "Technology")
			if techRaw ~= nil then
				local techEnum = resolveEnumItem(Enum.Technology, tostring(techRaw), nil)
				if techEnum then
					setPropSafe(Lighting, "Technology", techEnum)
				else
					table.insert(warnings, `Invalid Lighting.Technology '{tostring(techRaw)}'`)
				end
			end

			local numProps = {
				{ "clockTime", "ClockTime" },
				{ "geographicLatitude", "GeographicLatitude" },
				{ "brightness", "Brightness" },
				{ "shadowSoftness", "ShadowSoftness" },
				{ "environmentDiffuseScale", "EnvironmentDiffuseScale" },
				{ "environmentSpecularScale", "EnvironmentSpecularScale" },
				{ "exposureCompensation", "ExposureCompensation" },
				{ "fogStart", "FogStart" },
				{ "fogEnd", "FogEnd" },
			}
			for _, pair in numProps do
				local raw = pickKey(lightCfg, pair[1], pair[2])
				if raw ~= nil then
					local n = tonumber(raw)
					if n ~= nil then
						setPropSafe(Lighting, pair[2], n)
					end
				end
			end

			local gs = pickKey(lightCfg, "globalShadows", "GlobalShadows")
			if type(gs) == "boolean" then
				setPropSafe(Lighting, "GlobalShadows", gs)
			end

			local colProps = {
				{ "ambient", "Ambient" },
				{ "outdoorAmbient", "OutdoorAmbient" },
				{ "colorShiftTop", "ColorShift_Top" },
				{ "colorShiftBottom", "ColorShift_Bottom" },
				{ "fogColor", "FogColor" },
			}
			for _, pair in colProps do
				local raw = pickKey(lightCfg, pair[1], pair[2])
				if raw ~= nil then
					local c = parseColor3(raw)
					if c then
						setPropSafe(Lighting, pair[2], c)
					end
				end
			end
			table.insert(appliedEffects, "Lighting")
		end

		if atmoCfg == false then
			for _, child in Lighting:GetChildren() do
				if child:IsA("Atmosphere") then
					pcall(function()
						child:Destroy()
					end)
				end
			end
		elseif type(atmoCfg) == "table" then
			local atmo = ensureLightingEffect("Atmosphere", "PolarisAtmosphere", clearDuplicates)
			for _, pair in { { "density", "Density" }, { "offset", "Offset" }, { "glare", "Glare" }, { "haze", "Haze" } } do
				local raw = pickKey(atmoCfg, pair[1], pair[2])
				if raw ~= nil then
					local n = tonumber(raw)
					if n ~= nil then
						setPropSafe(atmo, pair[2], n)
					end
				end
			end
			for _, pair in { { "color", "Color" }, { "decay", "Decay" } } do
				local raw = pickKey(atmoCfg, pair[1], pair[2])
				if raw ~= nil then
					local c = parseColor3(raw)
					if c then
						setPropSafe(atmo, pair[2], c)
					end
				end
			end
			table.insert(appliedEffects, "Atmosphere")
		end

		if bloomCfg == false then
			for _, child in Lighting:GetChildren() do
				if child:IsA("BloomEffect") then
					setPropSafe(child, "Enabled", false)
				end
			end
		elseif type(bloomCfg) == "table" then
			local bloom = ensureLightingEffect("BloomEffect", "PolarisBloom", clearDuplicates)
			local en = pickKey(bloomCfg, "enabled", "Enabled")
			if type(en) == "boolean" then
				setPropSafe(bloom, "Enabled", en)
			else
				setPropSafe(bloom, "Enabled", true)
			end
			for _, pair in { { "intensity", "Intensity" }, { "size", "Size" }, { "threshold", "Threshold" } } do
				local raw = pickKey(bloomCfg, pair[1], pair[2])
				if raw ~= nil then
					local n = tonumber(raw)
					if n ~= nil then
						setPropSafe(bloom, pair[2], n)
					end
				end
			end
			table.insert(appliedEffects, "BloomEffect")
		end

		if raysCfg == false then
			for _, child in Lighting:GetChildren() do
				if child:IsA("SunRaysEffect") then
					setPropSafe(child, "Enabled", false)
				end
			end
		elseif type(raysCfg) == "table" then
			local rays = ensureLightingEffect("SunRaysEffect", "PolarisSunRays", clearDuplicates)
			local en = pickKey(raysCfg, "enabled", "Enabled")
			if type(en) == "boolean" then
				setPropSafe(rays, "Enabled", en)
			else
				setPropSafe(rays, "Enabled", true)
			end
			for _, pair in { { "intensity", "Intensity" }, { "spread", "Spread" } } do
				local raw = pickKey(raysCfg, pair[1], pair[2])
				if raw ~= nil then
					local n = tonumber(raw)
					if n ~= nil then
						setPropSafe(rays, pair[2], n)
					end
				end
			end
			table.insert(appliedEffects, "SunRaysEffect")
		end

		if ccCfg == false then
			for _, child in Lighting:GetChildren() do
				if child:IsA("ColorCorrectionEffect") then
					setPropSafe(child, "Enabled", false)
				end
			end
		elseif type(ccCfg) == "table" then
			local cc = ensureLightingEffect("ColorCorrectionEffect", "PolarisColorCorrection", clearDuplicates)
			local en = pickKey(ccCfg, "enabled", "Enabled")
			if type(en) == "boolean" then
				setPropSafe(cc, "Enabled", en)
			else
				setPropSafe(cc, "Enabled", true)
			end
			for _, pair in { { "brightness", "Brightness" }, { "contrast", "Contrast" }, { "saturation", "Saturation" } } do
				local raw = pickKey(ccCfg, pair[1], pair[2])
				if raw ~= nil then
					local n = tonumber(raw)
					if n ~= nil then
						setPropSafe(cc, pair[2], n)
					end
				end
			end
			local tint = pickKey(ccCfg, "tintColor", "TintColor")
			if tint ~= nil then
				local c = parseColor3(tint)
				if c then
					setPropSafe(cc, "TintColor", c)
				end
			end
			table.insert(appliedEffects, "ColorCorrectionEffect")
		end

		if skyCfg == false then
			for _, child in Lighting:GetChildren() do
				if child:IsA("Sky") then
					pcall(function()
						child:Destroy()
					end)
				end
			end
		elseif type(skyCfg) == "table" then
			local sky = ensureLightingEffect("Sky", "PolarisSky", clearDuplicates)
			local cbs = pickKey(skyCfg, "celestialBodiesShown", "CelestialBodiesShown")
			if type(cbs) == "boolean" then
				setPropSafe(sky, "CelestialBodiesShown", cbs)
			end
			for _, pair in {
				{ "sunAngularSize", "SunAngularSize" },
				{ "moonAngularSize", "MoonAngularSize" },
				{ "starCount", "StarCount" },
			} do
				local raw = pickKey(skyCfg, pair[1], pair[2])
				if raw ~= nil then
					local n = tonumber(raw)
					if n ~= nil then
						setPropSafe(sky, pair[2], n)
					end
				end
			end
			for _, pair in {
				{ "skyboxBk", "SkyboxBk" },
				{ "skyboxDn", "SkyboxDn" },
				{ "skyboxFt", "SkyboxFt" },
				{ "skyboxLf", "SkyboxLf" },
				{ "skyboxRt", "SkyboxRt" },
				{ "skyboxUp", "SkyboxUp" },
				{ "sunTextureId", "SunTextureId" },
				{ "moonTextureId", "MoonTextureId" },
			} do
				local raw = pickKey(skyCfg, pair[1], pair[2])
				local url = normalizeAssetUrl(raw)
				if url then
					setPropSafe(sky, pair[2], url)
				end
			end
			table.insert(appliedEffects, "Sky")
		end
	end

	if withUndo ~= false and not RunService:IsRunning() then
		recording.run("Polaris: Apply Lighting", applyAll, false)
	else
		applyAll()
	end

	local out: { [string]: any } = {
		ok = true,
		preset = presetKey or "custom",
		applied = appliedEffects,
		lighting = collectLightingSummary(),
	}
	if #warnings > 0 then
		out.warnings = warnings
	end
	return out
end

local function catmullRomSample(pts: { Vector3 }, maxStep: number): ({ Vector3 }, number)
	local n = #pts
	local out: { Vector3 } = {}
	local totalLen = 0
	for i = 1, n - 1 do
		local p0 = pts[math.max(1, i - 1)]
		local p1 = pts[i]
		local p2 = pts[i + 1]
		local p3 = pts[math.min(n, i + 2)]
		local chord = (p2 - p1).Magnitude
		totalLen += chord
		local steps = math.clamp(math.ceil(chord / maxStep), 2, 64)
		local startJ = if i == 1 then 0 else 1
		for j = startJ, steps do
			local t = j / steps
			local t2 = t * t
			local t3 = t2 * t
			local sample = 0.5 * (
				(2 * p1)
				+ (-p0 + p2) * t
				+ (2 * p0 - 5 * p1 + 4 * p2 - p3) * t2
				+ (-p0 + 3 * p1 - 3 * p2 + p3) * t3
			)
			table.insert(out, sample)
		end
	end
	return out, totalLen
end

-- Native builtin #5 & #6: polaris_terrain_river & polaris_terrain_path (chunked smooth voxel SDF, zero loadstring).
function StudioQuery.terrainSpline(data: any, withUndo: boolean?): { [string]: any }
	local kind = if type(data.kind) == "string" and string.lower(data.kind) == "path" then "path" else "river"
	local rawPoints = data.points
	if type(rawPoints) ~= "table" or #rawPoints < 2 then
		return { ok = false, error = `terrain_{kind} requires at least 2 points in 'points'` }
	end

	local controlPoints: { Vector3 } = {}
	for idx, rawPt in rawPoints do
		local v = parseVec3Table(rawPt)
		if not v then
			return { ok = false, error = `Invalid point at index {idx}: expected \{x,y,z} or [x,y,z]` }
		end
		table.insert(controlPoints, v)
	end

	local terrain = workspace.Terrain
	if not terrain then
		return { ok = false, error = "Workspace.Terrain is not available" }
	end

	local isRiver = kind == "river"
	local width = math.clamp(tonumber(data.width) or (if isRiver then 16 else 10), 4, 200)
	local depth = math.clamp(tonumber(data.depth) or (if isRiver then 6 else 0), if isRiver then 2 else 0, 80)
	local halfW = width * 0.5

	local bankWidth = math.clamp(
		tonumber(data.bankWidth) or math.max(4, width * 0.45),
		0,
		60
	)
	local borderWidth = math.clamp(tonumber(data.borderWidth) or 3, 0, 40)
	local outerR = if isRiver then (halfW + bankWidth) else (halfW + borderWidth)

	local bankMat = resolveEnumItem(
		Enum.Material,
		data.bankMaterial or data.material,
		if isRiver then Enum.Material.Sand else Enum.Material.Cobblestone
	)
	local bedMat = resolveEnumItem(Enum.Material, data.bedMaterial, bankMat)
	local pathMat = resolveEnumItem(
		Enum.Material,
		data.material or data.bankMaterial,
		Enum.Material.Cobblestone
	)
	local borderMat: Enum.Material? = if type(data.borderMaterial) == "string" and data.borderMaterial ~= ""
		then resolveEnumItem(Enum.Material, data.borderMaterial, nil)
		else nil

	local waterSurfaceOffset = math.clamp(
		tonumber(data.waterSurfaceOffset) or 1.2,
		0,
		math.max(0.5, depth * 0.8)
	)
	local flatten = if type(data.flatten) == "boolean" then data.flatten else true
	local clearAbove = math.clamp(tonumber(data.clearAbove) or 6, 0, 40)
	local snapToTerrain = if type(data.snapToTerrain) == "boolean"
		then data.snapToTerrain
		else (not isRiver)

	-- Optional Terrain surface elevation sampling for waypoints
	local terrainRayParams = RaycastParams.new()
	terrainRayParams.FilterType = Enum.RaycastFilterType.Include
	terrainRayParams.FilterDescendantsInstances = { terrain }
	terrainRayParams.IgnoreWater = true

	if snapToTerrain and isRiver then
		for i, pt in controlPoints do
			local hit = workspace:Raycast(Vector3.new(pt.X, pt.Y + 500, pt.Z), Vector3.new(0, -1500, 0), terrainRayParams)
			if hit then
				controlPoints[i] = Vector3.new(pt.X, hit.Position.Y, pt.Z)
			end
		end
	end

	local samples, totalLength = catmullRomSample(controlPoints, 3.0)
	if #samples < 2 then
		return { ok = false, error = "Spline generated fewer than 2 samples" }
	end

	-- For paths with snapToTerrain, sample elevation smoothly along the spline and low-pass filter
	if snapToTerrain and not isRiver then
		for i, pt in samples do
			if i % 80 == 0 then
				task.wait()
			end
			local hit = workspace:Raycast(Vector3.new(pt.X, pt.Y + 500, pt.Z), Vector3.new(0, -1500, 0), terrainRayParams)
			if hit then
				samples[i] = Vector3.new(pt.X, hit.Position.Y, pt.Z)
			end
		end
		-- 3-pass smoothing filter so path height glides over hills without jagged steps
		for _ = 1, 3 do
			local nextY: { number } = {}
			nextY[1] = samples[1].Y
			nextY[#samples] = samples[#samples].Y
			for i = 2, #samples - 1 do
				nextY[i] = (samples[i - 1].Y + 2 * samples[i].Y + samples[i + 1].Y) * 0.25
			end
			for i = 1, #samples do
				local s = samples[i]
				samples[i] = Vector3.new(s.X, nextY[i], s.Z)
			end
		end
	end

	-- Bin spline segments into sparse 32x32 XZ voxel chunks so diagonal/long rivers only touch their corridor
	local CHUNK_SIZE = 32
	local RES = 4
	local padXZ = outerR + 8
	local yPadBelow = depth + 8
	local yPadAbove = if isRiver then math.max(12, depth * 1.3 + 12) else (clearAbove + 8)

	type ChunkBucket = {
		cx: number,
		cz: number,
		minY: number,
		maxY: number,
		segs: { number },
		segSeen: { [number]: boolean },
	}
	local chunkMap: { [string]: ChunkBucket } = {}
	local chunkList: { ChunkBucket } = {}

	for segIdx = 1, #samples - 1 do
		local a = samples[segIdx]
		local b = samples[segIdx + 1]
		local minX = math.min(a.X, b.X) - padXZ
		local maxX = math.max(a.X, b.X) + padXZ
		local minZ = math.min(a.Z, b.Z) - padXZ
		local maxZ = math.max(a.Z, b.Z) + padXZ
		local segMinY = math.min(a.Y, b.Y) - yPadBelow
		local segMaxY = math.max(a.Y, b.Y) + yPadAbove

		local cx0 = math.floor(minX / CHUNK_SIZE)
		local cx1 = math.floor(maxX / CHUNK_SIZE)
		local cz0 = math.floor(minZ / CHUNK_SIZE)
		local cz1 = math.floor(maxZ / CHUNK_SIZE)

		for cx = cx0, cx1 do
			for cz = cz0, cz1 do
				local key = `{cx},{cz}`
				local bucket = chunkMap[key]
				if not bucket then
					bucket = {
						cx = cx,
						cz = cz,
						minY = segMinY,
						maxY = segMaxY,
						segs = {},
						segSeen = {},
					}
					chunkMap[key] = bucket
					table.insert(chunkList, bucket)
				else
					if segMinY < bucket.minY then bucket.minY = segMinY end
					if segMaxY > bucket.maxY then bucket.maxY = segMaxY end
				end
				if not bucket.segSeen[segIdx] then
					bucket.segSeen[segIdx] = true
					table.insert(bucket.segs, segIdx)
				end
			end
		end
	end

	local chunksModified = 0
	local voxelsModified = 0
	local waterApplied: { [string]: any }? = nil

	local function applyTerrain()
		if isRiver then
			local wColor = if data.waterColor ~= nil then parseColor3(data.waterColor) else Color3.fromRGB(28, 128, 156)
			local wTrans = math.clamp(tonumber(data.waterTransparency) or 0.35, 0, 1)
			local wWaveSize = math.clamp(tonumber(data.waterWaveSize) or 0.12, 0, 1)
			local wWaveSpeed = math.clamp(tonumber(data.waterWaveSpeed) or 10, 0, 100)
			local wReflect = math.clamp(tonumber(data.waterReflectance) or 0.65, 0, 1)

			if wColor then
				pcall(function()
					terrain.WaterColor = wColor
				end)
			end
			pcall(function()
				terrain.WaterTransparency = wTrans
				terrain.WaterWaveSize = wWaveSize
				terrain.WaterWaveSpeed = wWaveSpeed
				terrain.WaterReflectance = wReflect
			end)
			waterApplied = {
				color = if wColor then formatColor3(wColor) else formatColor3(terrain.WaterColor),
				transparency = round2(wTrans),
				waveSize = round2(wWaveSize),
				waveSpeed = round2(wWaveSpeed),
				reflectance = round2(wReflect),
			}
		end

		for chunkIdx, bucket in chunkList do
			-- Yield every 2 chunks so Studio remains responsive even on huge rivers/roads
			if chunkIdx > 1 and (chunkIdx - 1) % 2 == 0 then
				task.wait()
			end

			local rMin = Vector3.new(bucket.cx * CHUNK_SIZE, bucket.minY, bucket.cz * CHUNK_SIZE)
			local rMax = Vector3.new((bucket.cx + 1) * CHUNK_SIZE, bucket.maxY, (bucket.cz + 1) * CHUNK_SIZE)
			local region = Region3.new(rMin, rMax):ExpandToGrid(RES)

			local materials, occupancies = terrain:ReadVoxels(region, RES)
			local sz = materials.Size
			local origin = region.CFrame.Position - region.Size * 0.5
			local segs = bucket.segs
			local chunkDirty = false

			for ix = 1, sz.X do
				local vx = origin.X + (ix - 0.5) * RES
				for iz = 1, sz.Z do
					local vz = origin.Z + (iz - 0.5) * RES

					-- Compute exact closest point on nearby spline segments in XZ
					local bestDistSq = math.huge
					local bestY = 0
					for _, segIdx in segs do
						local a = samples[segIdx]
						local b = samples[segIdx + 1]
						local abx = b.X - a.X
						local abz = b.Z - a.Z
						local lenSq = abx * abx + abz * abz
						local t = 0
						if lenSq > 1e-6 then
							t = math.clamp(((vx - a.X) * abx + (vz - a.Z) * abz) / lenSq, 0, 1)
						end
						local px = a.X + abx * t
						local pz = a.Z + abz * t
						local dx = vx - px
						local dz = vz - pz
						local dSq = dx * dx + dz * dz
						if dSq < bestDistSq then
							bestDistSq = dSq
							bestY = a.Y + (b.Y - a.Y) * t
						end
					end

					if bestDistSq > (outerR + RES) * (outerR + RES) then
						continue
					end
					local dXZ = math.sqrt(bestDistSq)
					local sy = bestY

					if isRiver then
						if dXZ <= halfW then
							local tNorm = dXZ / halfW
							local carveDepth = depth * (0.5 * (1 + math.cos(math.pi * tNorm)))
							local bedY = sy - carveDepth
							local waterY = sy - waterSurfaceOffset

							for iy = 1, sz.Y do
								local vy = origin.Y + (iy - 0.5) * RES
								local voxBottom = vy - RES * 0.5
								local voxTop = vy + RES * 0.5
								local curMat = materials[ix][iy][iz]
								local curOcc = occupancies[ix][iy][iz]
								local newMat = curMat
								local newOcc = curOcc

								if voxBottom >= waterY then
									if curOcc > 0 or curMat ~= Enum.Material.Air then
										newMat = Enum.Material.Air
										newOcc = 0
									end
								elseif voxTop > bedY then
									if vy > bedY then
										newMat = Enum.Material.Water
										newOcc = math.clamp((waterY - voxBottom) / RES, 0.25, 1)
									else
										newMat = bedMat
										newOcc = math.clamp((bedY - voxBottom) / RES, 0.5, 1)
									end
								elseif vy >= bedY - 8 then
									newMat = bedMat
									if curOcc < 1 or curMat == Enum.Material.Water or curMat == Enum.Material.Air then
										newOcc = 1
									end
								end

								if newMat ~= curMat or math.abs(newOcc - curOcc) > 0.01 then
									materials[ix][iy][iz] = newMat
									occupancies[ix][iy][iz] = newOcc
									chunkDirty = true
									voxelsModified += 1
								end
							end
						elseif dXZ <= outerR then
							local bankT = if bankWidth > 0.01 then (dXZ - halfW) / bankWidth else 1
							local maxBankY = sy + (bankT * bankT) * (depth * 1.15 + 8)
							local innerRim = dXZ <= halfW + 4.5
							local sealTopY = sy - waterSurfaceOffset * 0.35

							for iy = 1, sz.Y do
								local vy = origin.Y + (iy - 0.5) * RES
								local voxBottom = vy - RES * 0.5
								local curMat = materials[ix][iy][iz]
								local curOcc = occupancies[ix][iy][iz]
								local newMat = curMat
								local newOcc = curOcc

								if curOcc > 0 and curMat ~= Enum.Material.Water and vy > maxBankY + 2 then
									local shavedOcc = math.clamp((maxBankY - voxBottom) / RES, 0, 1)
									if shavedOcc <= 0.02 then
										newMat = Enum.Material.Air
										newOcc = 0
									else
										newOcc = math.min(curOcc, shavedOcc)
										newMat = bankMat
									end
								elseif innerRim and vy <= sealTopY and vy >= sy - depth - 4 then
									local rimOcc = math.clamp((sealTopY - voxBottom) / RES, 0, 1)
									if curOcc < rimOcc or curMat == Enum.Material.Water or curMat == Enum.Material.Air then
										newOcc = math.max(curOcc, rimOcc)
										newMat = bankMat
									elseif curOcc > 0.05 then
										newMat = bankMat
									end
								elseif curOcc > 0.05 and curMat ~= Enum.Material.Water and vy >= sy - depth - 4 and vy <= maxBankY + 2 then
									local isSurface = iy == sz.Y or occupancies[ix][iy + 1][iz] < 0.95 or vy >= sy - 4
									if isSurface then
										newMat = bankMat
									end
								end

								if newMat ~= curMat or math.abs(newOcc - curOcc) > 0.01 then
									materials[ix][iy][iz] = newMat
									occupancies[ix][iy][iz] = newOcc
									chunkDirty = true
									voxelsModified += 1
								end
							end
						end
					else
						-- kind == "path"
						local pathY = sy - depth
						if dXZ <= halfW then
							for iy = 1, sz.Y do
								local vy = origin.Y + (iy - 0.5) * RES
								local voxBottom = vy - RES * 0.5
								local curMat = materials[ix][iy][iz]
								local curOcc = occupancies[ix][iy][iz]
								local newMat = curMat
								local newOcc = curOcc

								if flatten then
									if vy > pathY + 2 and vy <= pathY + clearAbove + 2 then
										if curOcc > 0 and curMat ~= Enum.Material.Water then
											newMat = Enum.Material.Air
											newOcc = 0
										end
									elseif vy >= pathY - 6 and vy <= pathY + 2 then
										local targetOcc = math.clamp((pathY - voxBottom) / RES, 0, 1)
										if targetOcc > 0.02 then
											newOcc = targetOcc
											newMat = pathMat
										elseif curOcc > 0 and curMat ~= Enum.Material.Water then
											newMat = Enum.Material.Air
											newOcc = 0
										end
									end
								else
									if curOcc > 0.05 and curMat ~= Enum.Material.Water and vy >= pathY - 6 and vy <= pathY + 6 then
										local isSurface = iy == sz.Y or occupancies[ix][iy + 1][iz] < 0.95
										if isSurface then
											newMat = pathMat
										end
									end
								end

								if newMat ~= curMat or math.abs(newOcc - curOcc) > 0.01 then
									materials[ix][iy][iz] = newMat
									occupancies[ix][iy][iz] = newOcc
									chunkDirty = true
									voxelsModified += 1
								end
							end
						elseif dXZ <= outerR then
							local bT = if borderWidth > 0.01 then (dXZ - halfW) / borderWidth else 1
							local maxBorderY = pathY + bT * (clearAbove * 0.75 + 4)

							for iy = 1, sz.Y do
								local vy = origin.Y + (iy - 0.5) * RES
								local voxBottom = vy - RES * 0.5
								local curMat = materials[ix][iy][iz]
								local curOcc = occupancies[ix][iy][iz]
								local newMat = curMat
								local newOcc = curOcc

								if flatten and curOcc > 0 and curMat ~= Enum.Material.Water and vy > maxBorderY + 2 and vy <= pathY + clearAbove + 2 then
									local shavedOcc = math.clamp((maxBorderY - voxBottom) / RES, 0, 1)
									if shavedOcc <= 0.02 then
										newMat = Enum.Material.Air
										newOcc = 0
									else
										newOcc = math.min(curOcc, shavedOcc)
										if borderMat then
											newMat = borderMat
										end
									end
								elseif borderMat and curOcc > 0.05 and curMat ~= Enum.Material.Water and vy >= pathY - 6 and vy <= maxBorderY + 2 then
									local isSurface = iy == sz.Y or occupancies[ix][iy + 1][iz] < 0.95
									if isSurface then
										newMat = borderMat
									end
								end

								if newMat ~= curMat or math.abs(newOcc - curOcc) > 0.01 then
									materials[ix][iy][iz] = newMat
									occupancies[ix][iy][iz] = newOcc
									chunkDirty = true
									voxelsModified += 1
								end
							end
						end
					end
				end
			end

			if chunkDirty then
				terrain:WriteVoxels(region, RES, materials, occupancies)
				chunksModified += 1
			end
		end
	end

	local label = if isRiver then "Polaris: Terrain River" else "Polaris: Terrain Path"
	if withUndo ~= false and not RunService:IsRunning() then
		recording.run(label, applyTerrain, false)
	else
		applyTerrain()
	end

	local out: { [string]: any } = {
		ok = true,
		kind = kind,
		waypointCount = #controlPoints,
		sampleCount = #samples,
		totalLength = round2(totalLength),
		width = round2(width),
		depth = round2(depth),
		chunksProcessed = #chunkList,
		chunksModified = chunksModified,
		voxelsModified = voxelsModified,
	}
	if isRiver then
		out.bankWidth = round2(bankWidth)
		out.bankMaterial = bankMat.Name
		out.bedMaterial = bedMat.Name
		out.waterSurfaceOffset = round2(waterSurfaceOffset)
		out.water = waterApplied
	else
		out.material = pathMat.Name
		out.flatten = flatten
		out.snapToTerrain = snapToTerrain
		if borderMat then
			out.borderMaterial = borderMat.Name
			out.borderWidth = round2(borderWidth)
		end
	end
	return out
end

return StudioQuery
