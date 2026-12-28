--!strict
-- PlaytestClientRelay: bridges Client DataModel execution, tree/inspect/search/setProps,
-- UI checks & LogService back to the Playtest Server plugin via RemoteEvent/RemoteFunction
-- + temporary RunContext=Client Script (and PluginRpcFunc when the Client plugin loads).
-- Avoids HttpService (which Roblox blocks in Client DataModel during Play Solo) and
-- requires zero loadstring().

local Players = game:GetService("Players")
local ReplicatedStorage = game:GetService("ReplicatedStorage")
local RunService = game:GetService("RunService")

local PlaytestClientRelay = {}

local FOLDER_NAME = "_PolarisPlaytestRelay"
local MAX_BUFFER = 400

local activeFolder: Folder? = nil
local logEvent: RemoteEvent? = nil
local probeFunc: RemoteFunction? = nil
local pluginRpcFunc: RemoteFunction? = nil
local logConn: RBXScriptConnection? = nil
local ready = false
local readyPlayer: Player? = nil
local pluginReady = false
local pluginPlayer: Player? = nil
local directHttpActive = false
local started = false
local startError: string? = nil
local execSeq = 0

local onDirectHttpCallback: (() -> ())? = nil

local allClientLogs: { { [string]: any } } = {}
local pendingFlush: { { [string]: any } } = {}
local seenLogKeys: { [string]: boolean } = {}

local CLIENT_RELAY_SOURCE = [==[
local CollectionService = game:GetService("CollectionService")
local LogService = game:GetService("LogService")
local Players = game:GetService("Players")
local RunService = game:GetService("RunService")
local StarterGui = game:GetService("StarterGui")

if not RunService:IsClient() then
	return
end

local container = script.Parent
if not container then
	return
end

local logEvent = container:WaitForChild("LogEvent", 10)
local probeFunc = container:WaitForChild("ProbeFunc", 10)
if not logEvent or not logEvent:IsA("RemoteEvent") or not probeFunc or not probeFunc:IsA("RemoteFunction") then
	return
end

local function round2(n)
	return math.floor(n * 100 + 0.5) / 100
end

local function isEngineAssetError(msg)
	local low = string.lower(msg or "")
	if string.find(low, "unable to generate surfaceappearance", 1, true)
		or string.find(low, "asset type does not match requested type", 1, true)
		or string.find(low, "invalid contentid", 1, true)
		or string.find(low, "invalid content", 1, true)
	then
		return true
	end
	if string.find(low, "surfaceappearance", 1, true)
		and (string.find(low, "unable", 1, true) or string.find(low, "failed", 1, true) or string.find(low, "error", 1, true))
	then
		return true
	end
	if (string.find(low, "failed to load", 1, true) or string.find(low, "unable to download", 1, true))
		and (string.find(low, "rbxassetid", 1, true) or string.find(low, "texture", 1, true) or string.find(low, "image", 1, true))
	then
		return true
	end
	return false
end

local function mapMessageType(msgType)
	if msgType == Enum.MessageType.MessageError then
		return "error"
	elseif msgType == Enum.MessageType.MessageWarning then
		return "warn"
	end
	return nil
end

local function mapFullMessageType(msgType)
	if msgType == Enum.MessageType.MessageError then
		return "error"
	elseif msgType == Enum.MessageType.MessageWarning then
		return "warn"
	elseif msgType == Enum.MessageType.MessageInfo then
		return "info"
	end
	return "output"
end

local MAX_LOG_LINE_CHARS = 1000
local TRUNC_SUFFIX = "... <truncated>"
local MAX_LOG_PREFIX = MAX_LOG_LINE_CHARS - #TRUNC_SUFFIX

local function truncateLine(raw)
	if #raw <= MAX_LOG_LINE_CHARS then
		return raw
	end
	return string.sub(raw, 1, MAX_LOG_PREFIX) .. TRUNC_SUFFIX
end

local pending = {}
local seen = {}

-- Full client LogService buffer (all levels: error, warn, info, output) for polaris_logs(mode="client")
local MAX_FULL_LOGS = 250
local fullLogs = {}
local fullByKey = {}

local function recordFullLog(level, msg, ts, assetErr)
	if type(msg) ~= "string" or msg == "" then
		return
	end
	local trimmed = truncateLine(msg)
	local effLevel = (assetErr and level ~= "error") and "error" or level
	local now = (type(ts) == "number" and ts > 0) and math.floor(ts) or math.floor(os.time())
	local key = effLevel .. "\0" .. trimmed
	local existing = fullByKey[key]
	if existing then
		existing.count += 1
		existing.ts = now
		if assetErr then
			existing.assetError = true
		end
		return
	end
	local entry = {
		ts = now,
		role = "client",
		level = effLevel,
		msg = trimmed,
		count = 1,
		assetError = assetErr and true or nil,
	}
	fullByKey[key] = entry
	table.insert(fullLogs, entry)
	if #fullLogs > MAX_FULL_LOGS then
		local evicted = table.remove(fullLogs, 1)
		if evicted then
			local ek = evicted.level .. "\0" .. evicted.msg
			if fullByKey[ek] == evicted then
				fullByKey[ek] = nil
			end
		end
	end
end

local function recordLog(level, msg, ts)
	if not level or type(msg) ~= "string" or msg == "" then
		return
	end
	local trimmed = truncateLine(msg)
	local key = level .. "|" .. trimmed
	if seen[key] then
		return
	end
	seen[key] = true
	table.insert(pending, {
		ts = ts or os.time(),
		role = "client",
		level = level,
		msg = trimmed,
		count = 1,
		assetError = isEngineAssetError(trimmed),
	})
end

LogService.MessageOut:Connect(function(message, messageType)
	local fullLvl = mapFullMessageType(messageType)
	local assetErr = isEngineAssetError(message)
	recordFullLog(fullLvl, message, os.time(), assetErr)
	local lvl = mapMessageType(messageType)
	if lvl or assetErr then
		recordLog(lvl or "error", message, os.time())
	end
end)

-- Backfill early startup warnings/errors emitted before ClientRelay attached
pcall(function()
	local hist = LogService:GetLogHistory()
	local cutoff = math.max(0, math.floor(os.time()) - 6)
	for _, item in ipairs(hist) do
		local ts = tonumber(item.timestamp) or 0
		if ts == 0 or ts >= cutoff then
			local msg = tostring(item.message or "")
			local fullLvl = mapFullMessageType(item.messageType)
			local assetErr = isEngineAssetError(msg)
			recordFullLog(fullLvl, msg, ts > 0 and ts or os.time(), assetErr)
			local lvl = mapMessageType(item.messageType)
			if lvl or assetErr then
				recordLog(lvl or "error", msg, ts > 0 and ts or os.time())
			end
		end
	end
end)

local function collectHistory(sinceTs)
	local out = {}
	local ok, hist = pcall(function()
		return LogService:GetLogHistory()
	end)
	if not ok or type(hist) ~= "table" then
		return out
	end
	for _, item in ipairs(hist) do
		local lvl = mapMessageType(item.messageType)
		local ts = tonumber(item.timestamp) or 0
		if lvl and (not sinceTs or ts == 0 or ts >= sinceTs) then
			local msg = truncateLine(tostring(item.message or ""))
			table.insert(out, {
				ts = ts > 0 and ts or os.time(),
				role = "client",
				level = lvl,
				msg = msg,
				count = 1,
				assetError = isEngineAssetError(msg),
			})
		end
	end
	return out
end

local function queryClientLogs(data)
	data = type(data) == "table" and data or {}
	if data.includeHistory == true then
		local ok, hist = pcall(function()
			return LogService:GetLogHistory()
		end)
		if ok and type(hist) == "table" then
			local minTs = tonumber(data.sinceTs) or 0
			for _, item in ipairs(hist) do
				local ts = tonumber(item.timestamp) or 0
				if minTs <= 0 or ts == 0 or ts >= minTs then
					local msg = tostring(item.message or "")
					local fullLvl = mapFullMessageType(item.messageType)
					recordFullLog(fullLvl, msg, ts > 0 and ts or os.time(), isEngineAssetError(msg))
				end
			end
		end
	end

	local lvl = string.lower(tostring(data.level or "warn"))
	local maxItems = math.clamp(tonumber(data.limit) or 30, 1, MAX_FULL_LOGS)
	local needle = (type(data.contains) == "string" and data.contains ~= "") and string.lower(data.contains) or nil
	local minTs = (type(data.sinceTs) == "number" and data.sinceTs > 0) and data.sinceTs or nil

	local matched = {}
	for _, entry in ipairs(fullLogs) do
		local passLevel = if lvl == "error"
			then entry.level == "error"
			elseif lvl == "warn" then (entry.level == "warn" or entry.level == "error")
			else true
		local passTime = (not minTs) or (entry.ts >= minTs)
		if passLevel and passTime then
			if not needle or string.find(string.lower(entry.msg), needle, 1, true) then
				table.insert(matched, entry)
			end
		end
	end

	local totalMatched = #matched
	local out = {}
	local startIdx = math.max(1, totalMatched - maxItems + 1)
	for i = startIdx, totalMatched do
		local e = matched[i]
		local item = {
			ts = e.ts,
			level = e.level,
			msg = e.msg,
		}
		if e.count and e.count > 1 then
			item.count = e.count
		end
		if e.assetError then
			item.assetError = true
		end
		table.insert(out, item)
	end

	local totalBuffered = #fullLogs
	if data.clear == true then
		table.clear(fullLogs)
		table.clear(fullByKey)
	end

	return {
		ok = true,
		level = lvl,
		totalBuffered = totalBuffered,
		totalMatched = totalMatched,
		truncated = totalMatched > #out,
		logs = out,
	}
end

-- Sanitizer & formatters for Client exec / tree / inspect / search
local MAX_LOG_ENTRIES = 250
local MAX_TABLE_ENTRIES = 200
local MAX_TOTAL_NODES = 1500
local MAX_STRING_BYTES = 8192

local function formatArgs(...)
	local parts = {}
	for i = 1, select("#", ...) do
		parts[i] = tostring(select(i, ...))
	end
	return table.concat(parts, "\t")
end

local function sanitizeValue(value, seenTbl, depth, budget)
	local d = depth or 0
	local b = budget or { n = 0 }
	b.n += 1
	if b.n > MAX_TOTAL_NODES then
		return "<truncated>"
	end
	if d > 8 then
		return tostring(value)
	end

	local t = typeof(value)
	if t == "nil" or t == "boolean" then
		return value
	elseif t == "string" then
		if #value > MAX_STRING_BYTES then
			return string.sub(value, 1, MAX_STRING_BYTES) .. "... <truncated " .. tostring(#value - MAX_STRING_BYTES) .. " bytes>"
		end
		return value
	elseif t == "number" then
		if value ~= value or value == math.huge or value == -math.huge then
			return tostring(value)
		end
		return value
	elseif t == "Instance" then
		return value:GetFullName()
	elseif t == "EnumItem" then
		return tostring(value)
	elseif t == "table" then
		local visited = seenTbl or {}
		if visited[value] then
			return "<cycle>"
		end
		visited[value] = true

		local out = {}
		local isArray = true
		local count = 0
		for k in pairs(value) do
			count += 1
			if type(k) ~= "number" or k < 1 or k > count or math.floor(k) ~= k then
				isArray = false
			end
		end

		if isArray then
			local limit = math.min(count, MAX_TABLE_ENTRIES)
			for i = 1, limit do
				out[i] = sanitizeValue(value[i], visited, d + 1, b)
			end
			if count > limit then
				out[limit + 1] = "<truncated " .. tostring(count - limit) .. " items>"
			end
		else
			local written = 0
			for k, v in pairs(value) do
				if written >= MAX_TABLE_ENTRIES then
					out["__truncated"] = count - written
					break
				end
				written += 1
				out[tostring(k)] = sanitizeValue(v, visited, d + 1, b)
			end
		end

		visited[value] = nil
		return out
	else
		return tostring(value)
	end
end

local function runClientExecModule(moduleName, timeoutMs)
	local started = os.clock()
	local logs = {}
	local droppedLogs = 0
	local function addLog(level, msg)
		if #logs < MAX_LOG_ENTRIES then
			if #msg > 1000 then
				msg = string.sub(msg, 1, 985) .. "... <truncated>"
			end
			table.insert(logs, { level = level, message = msg })
		else
			droppedLogs += 1
		end
	end

	local mod = container:WaitForChild(moduleName, 5)
	if not mod or not mod:IsA("ModuleScript") then
		return {
			ok = false,
			errorCode = "CLIENT_EXEC_MODULE_MISSING",
			result = nil,
			logs = logs,
			error = "Temporary client exec ModuleScript did not replicate to Client DataModel",
			traceback = nil,
			mode = "client",
			durationMs = math.floor((os.clock() - started) * 1000),
		}
	end

	-- Capture exact Luau compile diagnostic if require(mod) fails
	local compileLog = nil
	local errConn = LogService.MessageOut:Connect(function(msg, msgType)
		if msgType == Enum.MessageType.MessageError and not compileLog and string.find(msg, moduleName, 1, true) then
			compileLog = msg
		end
	end)

	local reqOk, factoryOrErr = pcall(require, mod)
	pcall(function()
		errConn:Disconnect()
	end)

	if not reqOk or type(factoryOrErr) ~= "function" then
		return {
			ok = false,
			errorCode = "LUAU_COMPILE_ERROR",
			result = nil,
			logs = logs,
			error = compileLog or tostring(factoryOrErr or "Failed to compile client ModuleScript"),
			traceback = nil,
			mode = "client",
			durationMs = math.floor((os.clock() - started) * 1000),
		}
	end

	local capturedPrint = function(...)
		addLog("print", formatArgs(...))
		print(...)
	end
	local capturedWarn = function(...)
		addLog("warn", formatArgs(...))
		warn(...)
	end

	local timeoutSec = math.clamp((tonumber(timeoutMs) or 15000) / 1000, 1, 300)
	local finished = false
	local ok = false
	local returnValue = nil
	local errorCode = nil
	local errorMsg = nil
	local traceback = nil

	local execThread = task.spawn(function()
		local capturedErr = nil
		local capturedTrace = nil
		local success, res = xpcall(function()
			return factoryOrErr(capturedPrint, capturedWarn)
		end, function(err)
			capturedErr = tostring(err)
			capturedTrace = debug.traceback(tostring(err), 2)
			return capturedErr
		end)
		if success then
			ok = true
			returnValue = sanitizeValue(res)
		else
			ok = false
			errorMsg = capturedErr or tostring(res)
			traceback = capturedTrace
		end
		finished = true
	end)

	local deadline = os.clock() + timeoutSec
	while not finished and os.clock() < deadline do
		task.wait(0.02)
	end

	if not finished then
		pcall(task.cancel, execThread)
		ok = false
		errorCode = "EXEC_TIMEOUT"
		errorMsg = "Client execution timed out after " .. tostring(timeoutSec) .. "s"
	end

	if droppedLogs > 0 then
		table.insert(logs, { level = "warn", message = "<truncated " .. tostring(droppedLogs) .. " additional log lines>" })
	end

	return {
		ok = ok,
		errorCode = errorCode,
		result = returnValue,
		logs = logs,
		error = errorMsg,
		traceback = traceback,
		mode = "client",
		durationMs = math.floor((os.clock() - started) * 1000),
	}
end

-- Client DataModel path resolution + tree / inspect / search / setProps
local CLIENT_ROOT_SERVICES = {
	"Workspace",
	"Players",
	"ReplicatedStorage",
	"ReplicatedFirst",
	"StarterGui",
	"StarterPack",
	"StarterPlayer",
	"Lighting",
	"SoundService",
	"Teams",
}

local function splitPathSegments(pathStr)
	local segments = {}
	local buf = {}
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

local function resolveClientPath(pathStr)
	if type(pathStr) ~= "string" or pathStr == "" or pathStr == "game" then
		return game, nil
	end
	local cleaned = string.gsub(pathStr, "^game[%.%/]", "")
	if cleaned == "" then
		return game, nil
	end
	local current = game
	for _, segment in ipairs(splitPathSegments(cleaned)) do
		local nextInst = nil
		if current == Players and segment == "LocalPlayer" then
			nextInst = Players.LocalPlayer
		else
			nextInst = current:FindFirstChild(segment)
			if not nextInst and current == game then
				local ok, svc = pcall(function()
					return game:GetService(segment)
				end)
				if ok and svc then
					nextInst = svc
				end
			end
		end
		if not nextInst then
			return nil, (current == game and "game" or current:GetFullName())
		end
		current = nextInst
	end
	return current, nil
end

local function matchesClassFilter(inst, filters)
	if not filters or #filters == 0 then
		return true
	end
	for _, cls in ipairs(filters) do
		if inst.ClassName == cls or inst:IsA(cls) then
			return true
		end
	end
	return false
end

local function vec3Obj(v)
	return { x = round2(v.X), y = round2(v.Y), z = round2(v.Z) }
end

local function buildClientTree(data)
	data = type(data) == "table" and data or {}
	local pathStr = (type(data.path) == "string" and data.path ~= "") and data.path or "game"
	local root, lastValid = resolveClientPath(pathStr)
	if not root then
		return {
			ok = false,
			error = "Instance not found: " .. pathStr,
			lastValidPath = lastValid,
		}
	end

	local maxDepth = math.clamp(tonumber(data.depth) or 2, 0, 6)
	local maxNodes = math.clamp(tonumber(data.maxNodes) or 60, 1, 250)
	local maxChildren = math.clamp(tonumber(data.maxChildren) or 24, 4, 100)
	local classFilter = (type(data.classFilter) == "table" and #data.classFilter > 0) and data.classFilter or nil
	local scriptsOnly = data.scriptsOnly == true
	local includeBounds = data.bounds == true

	local visited = 0
	local truncated = false

	local function getKids(inst)
		if inst == game then
			local svcs = {}
			for _, name in ipairs(CLIENT_ROOT_SERVICES) do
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

	local function walk(inst, depth)
		if visited >= maxNodes then
			truncated = true
			return nil
		end
		local kids = getKids(inst)
		local isLeafMatch = (not scriptsOnly or inst:IsA("LuaSourceContainer")) and matchesClassFilter(inst, classFilter)
		local childNodes = {}
		local omittedChildren = 0
		local omittedByClass = {}

		if depth < maxDepth then
			for _, child in ipairs(kids) do
				if #childNodes >= maxChildren then
					omittedChildren += 1
					omittedByClass[child.ClassName] = (omittedByClass[child.ClassName] or 0) + 1
					continue
				end
				if visited >= maxNodes then
					truncated = true
					break
				end
				local sub = walk(child, depth + 1)
				if sub then
					table.insert(childNodes, sub)
				end
			end
		end

		if (classFilter or scriptsOnly) and depth > 0 and not isLeafMatch and #childNodes == 0 then
			return nil
		end

		visited += 1
		local node = {
			name = inst.Name,
			class = inst.ClassName,
			childCount = #kids,
		}
		if includeBounds then
			if inst:IsA("BasePart") then
				node.pos = vec3Obj(inst.Position)
				node.size = vec3Obj(inst.Size)
			elseif inst:IsA("Model") then
				local okBb, cf, sz = pcall(function()
					return inst:GetBoundingBox()
				end)
				if okBb and typeof(cf) == "CFrame" and typeof(sz) == "Vector3" and sz.Magnitude > 0 then
					node.pos = vec3Obj(cf.Position)
					node.size = vec3Obj(sz)
				end
			end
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
	return {
		ok = true,
		path = root == game and "game" or root:GetFullName(),
		depth = maxDepth,
		nodeCount = visited,
		truncated = truncated,
		tree = tree,
	}
end

local function inspectClientInstance(data)
	data = type(data) == "table" and data or {}
	local pathStr = tostring(data.path or "")
	local inst, lastValid = resolveClientPath(pathStr)
	if not inst then
		return {
			ok = false,
			error = "Instance not found: " .. pathStr,
			lastValidPath = lastValid,
		}
	end

	local props = {}
	local propNames = type(data.properties) == "table" and data.properties or {
		"Enabled", "Visible", "Text", "Image", "Position", "Size",
		"AbsolutePosition", "AbsoluteSize", "BackgroundColor3", "BackgroundTransparency",
		"Anchored", "CanCollide", "Transparency", "CFrame", "Color", "Value",
		"WalkSpeed", "JumpPower", "Health", "MaxHealth", "FieldOfView", "CameraType",
	}
	for _, prop in ipairs(propNames) do
		local okProp, val = pcall(function()
			return inst[prop]
		end)
		if okProp and val ~= nil then
			props[prop] = sanitizeValue(val)
		end
	end

	local attrs = {}
	pcall(function()
		for k, v in pairs(inst:GetAttributes()) do
			attrs[tostring(k)] = sanitizeValue(v)
		end
	end)

	local tags = {}
	pcall(function()
		tags = CollectionService:GetTags(inst)
	end)

	local kids = inst:GetChildren()
	local childrenOut = nil
	if data.includeChildren ~= false then
		childrenOut = {}
		for i = 1, math.min(#kids, 80) do
			table.insert(childrenOut, {
				name = kids[i].Name,
				class = kids[i].ClassName,
			})
		end
	end

	return {
		ok = true,
		name = inst.Name,
		class = inst.ClassName,
		fullName = inst == game and "game" or inst:GetFullName(),
		parent = inst.Parent and inst.Parent:GetFullName() or nil,
		childCount = #kids,
		children = childrenOut,
		properties = props,
		attributes = attrs,
		tags = tags,
	}
end

local function searchClientInstances(data)
	data = type(data) == "table" and data or {}
	local root = resolveClientPath(data.path or "game")
	if not root then
		return { ok = false, error = "Instance not found: " .. tostring(data.path) }
	end
	local nameNeedle = (type(data.name) == "string" and data.name ~= "") and string.lower(data.name) or nil
	local classNeedle = (type(data.class) == "string" and data.class ~= "") and data.class or nil
	local attrNeedle = (type(data.attribute) == "string" and data.attribute ~= "") and data.attribute or nil
	local tagNeedle = (type(data.tag) == "string" and data.tag ~= "") and data.tag or nil
	local limit = math.clamp(tonumber(data.limit) or 30, 1, 200)

	local matches = {}
	local function visit(desc)
		if #matches >= limit then
			return
		end
		if nameNeedle and not string.find(string.lower(desc.Name), nameNeedle, 1, true) then
			return
		end
		if classNeedle and desc.ClassName ~= classNeedle and not desc:IsA(classNeedle) then
			return
		end
		if attrNeedle and desc:GetAttribute(attrNeedle) == nil then
			return
		end
		if tagNeedle and not CollectionService:HasTag(desc, tagNeedle) then
			return
		end
		table.insert(matches, {
			name = desc.Name,
			class = desc.ClassName,
			path = desc:GetFullName(),
		})
	end

	if root == game then
		for _, svcName in ipairs(CLIENT_ROOT_SERVICES) do
			local okSvc, svc = pcall(function()
				return game:GetService(svcName)
			end)
			if okSvc and svc then
				for _, d in ipairs(svc:GetDescendants()) do
					visit(d)
					if #matches >= limit then
						break
					end
				end
			end
			if #matches >= limit then
				break
			end
		end
	else
		for _, d in ipairs(root:GetDescendants()) do
			visit(d)
			if #matches >= limit then
				break
			end
		end
	end

	return {
		ok = true,
		count = #matches,
		matches = matches,
	}
end

local function setClientProps(data)
	data = type(data) == "table" and data or {}
	local inst = resolveClientPath(tostring(data.path or ""))
	if not inst then
		return { ok = false, error = "Instance not found: " .. tostring(data.path) }
	end
	local applied = {}
	local errors = {}
	if type(data.properties) == "table" then
		for k, v in pairs(data.properties) do
			local okSet, errSet = pcall(function()
				inst[k] = v
			end)
			if okSet then
				table.insert(applied, k)
			else
				table.insert(errors, tostring(k) .. ": " .. tostring(errSet))
			end
		end
	end
	if type(data.attributes) == "table" then
		for k, v in pairs(data.attributes) do
			local okSet, errSet = pcall(function()
				inst:SetAttribute(k, v)
			end)
			if okSet then
				table.insert(applied, "@" .. tostring(k))
			else
				table.insert(errors, "@" .. tostring(k) .. ": " .. tostring(errSet))
			end
		end
	end
	return {
		ok = #errors == 0,
		path = inst:GetFullName(),
		applied = applied,
		errors = errors,
	}
end

local function isGuiEffectivelyVisible(gui)
	local cur = gui
	while cur do
		if cur:IsA("LayerCollector") then
			return cur.Enabled
		elseif cur:IsA("GuiObject") then
			if not cur.Visible then
				return false
			end
		end
		cur = cur.Parent
	end
	return false
end

local function isShadowGuiName(name)
	local low = string.lower(name)
	return low == "shadow" or string.sub(low, -7) == "_shadow"
end

local function isExcludedFromOverlap(obj)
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

local function isGuiVisualLeaf(obj)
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

local function isAncestorOrDescendant(a, b)
	return a:IsDescendantOf(b) or b:IsDescendantOf(a)
end

local function getDarkGradientMinLuminance(grad)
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
	for _, kp in ipairs(keypoints) do
		local c = kp.Value
		local lum = 0.2126 * c.R + 0.7152 * c.G + 0.0722 * c.B
		if lum < minLum then
			minLum = lum
		end
	end
	return minLum
end

local function runNativeUiCheck()
	local lp = Players.LocalPlayer
	local playerGui = lp and lp:FindFirstChildOfClass("PlayerGui") or nil

	local issues = {}
	local textOverflowCount = 0
	local overlapCount = 0
	local darkGradientCount = 0
	local screenInsetsCount = 0
	local maxIssues = 60

	local function pushIssue(entry)
		if #issues < maxIssues then
			table.insert(issues, entry)
		end
	end

	local starterOri = tostring(StarterGui.ScreenOrientation)
	local playerOri = playerGui and tostring(playerGui.ScreenOrientation) or starterOri
	local sensorOrientation = (StarterGui.ScreenOrientation == Enum.ScreenOrientation.Sensor)
		or (playerGui ~= nil and playerGui.ScreenOrientation == Enum.ScreenOrientation.Sensor)

	if sensorOrientation then
		pushIssue({
			kind = "sensorOrientation",
			severity = "error",
			path = playerGui and playerGui:GetFullName() or "StarterGui",
			detail = "ScreenOrientation is Sensor (rotates unpredictably on mobile; lock LandscapeSensor or Portrait)",
		})
	end

	local function isExemptFromCoreUISafeInsets(gui)
		if string.find(string.lower(gui.Name), "backdrop", 1, true) ~= nil then
			return true
		end
		local okAttr, allowFull = pcall(function()
			return gui:GetAttribute("AllowFullScreenInsets")
		end)
		return okAttr and allowFull == true
	end

	if playerGui then
		for _, gui in ipairs(playerGui:GetChildren()) do
			if gui:IsA("ScreenGui") and gui.Enabled then
				local okInsets, insets = pcall(function()
					return gui.ScreenInsets
				end)
				if okInsets and insets ~= Enum.ScreenInsets.CoreUISafeInsets and not isExemptFromCoreUISafeInsets(gui) then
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

				local boxes = {}
				for _, desc in ipairs(gui:GetDescendants()) do
					if desc:IsA("GuiObject") and isGuiEffectivelyVisible(desc) then
						local sz = desc.AbsoluteSize
						local pos = desc.AbsolutePosition
						if sz.X >= 2 and sz.Y >= 2 then
							if (desc:IsA("TextLabel") or desc:IsA("TextButton") or desc:IsA("TextBox"))
								and desc.Text ~= ""
								and desc.TextTransparency < 0.95
							then
								if not desc.TextFits then
									textOverflowCount += 1
									local tb = desc.TextBounds
									pushIssue({
										kind = "textOverflow",
										severity = "error",
										path = desc:GetFullName(),
										text = string.sub(desc.Text, 1, 60),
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
		+ (sensorOrientation and 1 or 0)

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

probeFunc.OnClientInvoke = function(req)
	req = type(req) == "table" and req or {}

	-- Structured RPC operations routed from Playtest Server's role="client" bridge
	if req.op == "exec" then
		local okExec, resExec = pcall(runClientExecModule, tostring(req.moduleName or ""), req.timeoutMs)
		if okExec and type(resExec) == "table" then
			return resExec
		end
		return {
			ok = false,
			errorCode = "CLIENT_EXEC_ERROR",
			result = nil,
			logs = {},
			error = tostring(resExec),
			traceback = nil,
			mode = "client",
			durationMs = 0,
		}
	elseif req.op == "logs" then
		local okLogs, resLogs = pcall(queryClientLogs, req.data)
		return okLogs and resLogs or { ok = false, error = tostring(resLogs) }
	elseif req.op == "tree" then
		local okTree, resTree = pcall(buildClientTree, req.data)
		return okTree and resTree or { ok = false, error = tostring(resTree) }
	elseif req.op == "inspect" then
		local okIns, resIns = pcall(inspectClientInstance, req.data)
		return okIns and resIns or { ok = false, error = tostring(resIns) }
	elseif req.op == "search" then
		local okSrch, resSrch = pcall(searchClientInstances, req.data)
		return okSrch and resSrch or { ok = false, error = tostring(resSrch) }
	elseif req.op == "setProps" then
		local okSet, resSet = pcall(setClientProps, req.data)
		return okSet and resSet or { ok = false, error = tostring(resSet) }
	end

	-- Legacy smokeProbe payload (uiCheck + logs)
	local out = {
		ok = true,
		clientRelay = true,
		playerName = Players.LocalPlayer and Players.LocalPlayer.Name or nil,
	}
	if req.checkUi == true then
		local uiOk, uiRes = pcall(runNativeUiCheck)
		if uiOk then
			out.uiCheck = uiRes
		else
			out.uiCheck = { ok = false, error = tostring(uiRes) }
		end
	end
	if req.collectLogs ~= false then
		local logs = {}
		local localSeen = {}
		for _, e in ipairs(pending) do
			local k = tostring(e.level) .. "|" .. tostring(e.msg)
			if not localSeen[k] then
				localSeen[k] = true
				table.insert(logs, e)
			end
		end
		table.clear(pending)
		for _, e in ipairs(collectHistory(req.sinceTs)) do
			local k = tostring(e.level) .. "|" .. tostring(e.msg)
			if not localSeen[k] then
				localSeen[k] = true
				table.insert(logs, e)
			end
		end
		out.logs = logs
	end
	return out
end

-- Periodic flush of client warnings/errors back to Server plugin
task.spawn(function()
	while script.Parent do
		task.wait(0.5)
		if #pending > 0 then
			local batch = pending
			pending = {}
			pcall(function()
				logEvent:FireServer("logs", batch)
			end)
		end
	end
end)

-- Notify Server immediately that Client relay is live
pcall(function()
	logEvent:FireServer("ready", {
		player = Players.LocalPlayer and Players.LocalPlayer.Name or nil,
	})
end)
]==]

local function appendClientLogs(entries: any)
	if type(entries) ~= "table" then
		return
	end
	for _, raw in entries do
		if type(raw) == "table" and type(raw.msg) == "string" and raw.msg ~= "" then
			local level = if raw.level == "error" then "error" else "warn"
			local msg = if #raw.msg <= 1000 then raw.msg else (string.sub(raw.msg, 1, 985) .. "... <truncated>")
			local key = level .. "|" .. msg
			if not seenLogKeys[key] then
				seenLogKeys[key] = true
				local normalized: { [string]: any } = {
					ts = tonumber(raw.ts) or os.time(),
					role = "client",
					level = level,
					msg = msg,
					count = tonumber(raw.count) or 1,
					assetError = raw.assetError == true,
				}
				table.insert(allClientLogs, normalized)
				if #allClientLogs > MAX_BUFFER then
					table.remove(allClientLogs, 1)
				end
				table.insert(pendingFlush, normalized)
			end
		end
	end
end

local function invokeClientBounded(
	fn: RemoteFunction,
	targetPlayer: Player,
	payload: any,
	timeoutSec: number
): (boolean, boolean, any)
	local done = false
	local invokeOk = false
	local invokeRes: any = nil

	task.spawn(function()
		local ok, res = pcall(function()
			return fn:InvokeClient(targetPlayer, payload)
		end)
		invokeOk = ok
		invokeRes = res
		done = true
	end)

	local deadline = os.clock() + timeoutSec
	while not done and os.clock() < deadline do
		task.wait(0.03)
	end

	return done, invokeOk, invokeRes
end

local function waitForClientTarget(maxWaitSec: number): (Player?, boolean)
	local deadline = os.clock() + math.clamp(maxWaitSec, 0.2, 10.0)
	while os.clock() < deadline do
		if pluginReady then
			local p = if pluginPlayer and pluginPlayer.Parent == Players
				then pluginPlayer
				else Players:GetPlayers()[1]
			if p then
				return p, true
			end
		end
		if ready then
			local p = if readyPlayer and readyPlayer.Parent == Players
				then readyPlayer
				else Players:GetPlayers()[1]
			if p then
				return p, false
			end
		end
		task.wait(0.05)
	end

	local fallbackPlayer = if pluginPlayer and pluginPlayer.Parent == Players
		then pluginPlayer
		elseif readyPlayer and readyPlayer.Parent == Players then readyPlayer
		else Players:GetPlayers()[1]
	return fallbackPlayer, pluginReady
end

function PlaytestClientRelay.start(onReady: ((Player) -> ())?, onDirectHttp: (() -> ())?)
	if started then
		return
	end
	if not RunService:IsRunning() or not RunService:IsServer() then
		return
	end
	started = true
	ready = false
	readyPlayer = nil
	pluginReady = false
	pluginPlayer = nil
	directHttpActive = false
	onDirectHttpCallback = onDirectHttp
	startError = nil
	table.clear(allClientLogs)
	table.clear(pendingFlush)
	table.clear(seenLogKeys)

	local ok, err = pcall(function()
		local existing = ReplicatedStorage:FindFirstChild(FOLDER_NAME)
		if existing then
			existing:Destroy()
		end

		local folder = Instance.new("Folder")
		folder.Name = FOLDER_NAME
		folder.Archivable = false

		local ev = Instance.new("RemoteEvent")
		ev.Name = "LogEvent"
		ev.Archivable = false
		ev.Parent = folder

		local fn = Instance.new("RemoteFunction")
		fn.Name = "ProbeFunc"
		fn.Archivable = false
		fn.Parent = folder

		local pfn = Instance.new("RemoteFunction")
		pfn.Name = "PluginRpcFunc"
		pfn.Archivable = false
		pfn.Parent = folder

		local relayScript = Instance.new("Script")
		relayScript.Name = "ClientRelay"
		relayScript.Archivable = false
		relayScript.RunContext = Enum.RunContext.Client
		relayScript.Source = CLIENT_RELAY_SOURCE
		relayScript.Enabled = true
		relayScript.Parent = folder

		logConn = ev.OnServerEvent:Connect(function(player: Player, kind: any, payload: any)
			if kind == "ready" then
				local wasReady = ready or pluginReady
				ready = true
				readyPlayer = player
				if not wasReady and onReady then
					task.spawn(onReady, player)
				end
			elseif kind == "pluginReady" then
				local wasReady = ready or pluginReady
				pluginReady = true
				pluginPlayer = player
				ready = true
				readyPlayer = readyPlayer or player
				if not wasReady and onReady then
					task.spawn(onReady, player)
				end
			elseif kind == "directHttp" then
				directHttpActive = true
				ready = true
				readyPlayer = readyPlayer or player
				if onDirectHttpCallback then
					task.spawn(onDirectHttpCallback)
				end
			elseif kind == "logs" then
				ready = true
				readyPlayer = readyPlayer or player
				appendClientLogs(payload)
			end
		end)

		folder.Parent = ReplicatedStorage
		activeFolder = folder
		logEvent = ev
		probeFunc = fn
		pluginRpcFunc = pfn
	end)

	if not ok then
		startError = tostring(err)
	end
end

function PlaytestClientRelay.isReady(): boolean
	return ready or pluginReady
end

function PlaytestClientRelay.isPluginReady(): boolean
	return pluginReady
end

function PlaytestClientRelay.isDirectHttpActive(): boolean
	return directHttpActive
end

function PlaytestClientRelay.getStartError(): string?
	return startError
end

function PlaytestClientRelay.waitForReady(timeoutSec: number): boolean
	if ready or pluginReady then
		return true
	end
	if not started then
		PlaytestClientRelay.start(nil, nil)
	end
	local deadline = os.clock() + math.clamp(timeoutSec, 0.2, 15)
	while not (ready or pluginReady) and os.clock() < deadline do
		task.wait(0.05)
	end
	return ready or pluginReady
end

function PlaytestClientRelay.drainForDaemon(maxCount: number?): { { [string]: any } }
	local limit = maxCount or 60
	if #pendingFlush == 0 then
		return {}
	end
	local out: { { [string]: any } } = {}
	local count = math.min(#pendingFlush, limit)
	for i = 1, count do
		out[i] = pendingFlush[i]
	end
	if count >= #pendingFlush then
		table.clear(pendingFlush)
	else
		local rest = {}
		for i = count + 1, #pendingFlush do
			table.insert(rest, pendingFlush[i])
		end
		pendingFlush = rest
	end
	return out
end

function PlaytestClientRelay.getBufferedLogs(sinceTs: number?): { { [string]: any } }
	local out: { { [string]: any } } = {}
	for _, entry in allClientLogs do
		local ts = tonumber(entry.ts) or 0
		if not sinceTs or ts == 0 or ts >= sinceTs then
			table.insert(out, entry)
		end
	end
	return out
end

--- Executes arbitrary Luau code inside the Play Solo Client DataModel without loadstring().
--- Prefers the Client Plugin (PluginRpcFunc -> Executor with ModuleScript), and falls back
--- to a Server-created temporary replicated ModuleScript required by ClientRelay (ProbeFunc).
function PlaytestClientRelay.execClient(code: string, timeoutMs: number?): { [string]: any }
	local startedAt = os.clock()
	if not RunService:IsRunning() or not RunService:IsServer() then
		return {
			ok = false,
			errorCode = "NOT_IN_PLAY_MODE",
			result = nil,
			logs = {},
			error = "PlaytestClientRelay.execClient only runs in Playtest Server DataModel",
			traceback = nil,
			mode = "client",
			durationMs = 0,
		}
	end
	if not started then
		PlaytestClientRelay.start(nil, nil)
	end
	if startError then
		return {
			ok = false,
			errorCode = "CLIENT_RELAY_ERROR",
			result = nil,
			logs = {},
			error = "Client relay init failed: " .. startError,
			traceback = nil,
			mode = "client",
			durationMs = math.floor((os.clock() - startedAt) * 1000),
		}
	end

	local execTimeoutSec = math.clamp((tonumber(timeoutMs) or 15000) / 1000, 1, 300)
	local targetPlayer, usePluginRpc = waitForClientTarget(math.min(execTimeoutSec, 6.0))
	if not targetPlayer then
		return {
			ok = false,
			errorCode = "STUDIO_NOT_CONNECTED",
			result = nil,
			logs = {},
			error = "No Client Player connected in Play Solo yet; wait for Play Solo client to finish spawning",
			traceback = nil,
			mode = "client",
			durationMs = math.floor((os.clock() - startedAt) * 1000),
		}
	end

	-- Fast path: Client Plugin running with PluginSecurity in Client DataModel
	if usePluginRpc and pluginRpcFunc then
		local done, okInvoke, res = invokeClientBounded(pluginRpcFunc, targetPlayer, {
			op = "exec",
			code = code,
			timeoutMs = timeoutMs,
		}, execTimeoutSec + 1.5)
		if done and okInvoke and type(res) == "table" then
			res.mode = "client"
			return res
		end
		-- If PluginRpcFunc failed because client plugin unloaded, fall through to replicated ModuleScript
	end

	local folder = activeFolder
	local fn = probeFunc
	if not folder or not fn then
		return {
			ok = false,
			errorCode = "CLIENT_RELAY_UNAVAILABLE",
			result = nil,
			logs = {},
			error = "Client relay RemoteFunction not available",
			traceback = nil,
			mode = "client",
			durationMs = math.floor((os.clock() - startedAt) * 1000),
		}
	end

	-- Server creates temporary replicated ModuleScript in ReplicatedStorage._PolarisPlaytestRelay;
	-- ClientRelay requires it natively in the Client DataModel (zero loadstring needed!).
	execSeq += 1
	local modName = `__PolarisClientExec_{execSeq}_{math.floor(os.clock() * 100000)}`
	local tempMod: ModuleScript? = nil
	local modOk, modErr = pcall(function()
		local m = Instance.new("ModuleScript")
		m.Name = modName
		m.Archivable = false
		m.Source = "return function(print, warn, ...) " .. code .. "\nend"
		m.Parent = folder
		tempMod = m
	end)

	if not modOk or not tempMod then
		return {
			ok = false,
			errorCode = "LOADSTRING_DISABLED",
			result = nil,
			logs = {},
			error = "Failed to create temporary client ModuleScript: " .. tostring(modErr),
			traceback = nil,
			mode = "client",
			durationMs = math.floor((os.clock() - startedAt) * 1000),
		}
	end

	local done, okInvoke, res = invokeClientBounded(fn, targetPlayer, {
		op = "exec",
		moduleName = modName,
		timeoutMs = timeoutMs,
	}, execTimeoutSec + 2.0)

	pcall(function()
		if tempMod then
			tempMod:Destroy()
		end
	end)

	if not done then
		return {
			ok = false,
			errorCode = "EXEC_TIMEOUT",
			result = nil,
			logs = {},
			error = `Client execution timed out after {execTimeoutSec}s`,
			traceback = nil,
			mode = "client",
			durationMs = math.floor((os.clock() - startedAt) * 1000),
		}
	end

	if not okInvoke or type(res) ~= "table" then
		return {
			ok = false,
			errorCode = "CLIENT_EXEC_ERROR",
			result = nil,
			logs = {},
			error = "Client relay exec error: " .. tostring(res),
			traceback = nil,
			mode = "client",
			durationMs = math.floor((os.clock() - startedAt) * 1000),
		}
	end

	ready = true
	res.mode = "client"
	return res
end

--- Forwards a Client DataModel RPC (`tree`, `inspect`, `logs`, `search`, `setProps`, `diagnose`, ...)
--- to the Client Plugin (preferred) or ClientRelay fallback script.
function PlaytestClientRelay.rpcClient(op: string, data: any, timeoutSec: number?): { [string]: any }
	if not RunService:IsRunning() or not RunService:IsServer() then
		return { ok = false, error = "PlaytestClientRelay only runs in Playtest Server DataModel" }
	end
	if not started then
		PlaytestClientRelay.start(nil, nil)
	end
	if startError then
		return { ok = false, error = "Client relay init failed: " .. startError }
	end

	local maxWait = math.clamp(timeoutSec or 10.0, 1.0, 60.0)
	local targetPlayer, usePluginRpc = waitForClientTarget(math.min(maxWait, 5.0))
	if not targetPlayer then
		return {
			ok = false,
			errorCode = "STUDIO_NOT_CONNECTED",
			error = "No Client Player connected in Play Solo yet",
		}
	end

	if usePluginRpc and pluginRpcFunc then
		local done, okInvoke, res = invokeClientBounded(pluginRpcFunc, targetPlayer, {
			op = op,
			data = data,
		}, maxWait)
		if done and okInvoke and type(res) == "table" then
			return res
		end
	end

	local fn = probeFunc
	if not fn then
		return { ok = false, error = "Client relay RemoteFunction not available" }
	end

	if op ~= "logs" and op ~= "tree" and op ~= "inspect" and op ~= "search" and op ~= "setProps" then
		return {
			ok = false,
			error = `Client RPC '{op}' requires the Polaris plugin running in the Client DataModel`,
		}
	end

	local done, okInvoke, res = invokeClientBounded(fn, targetPlayer, {
		op = op,
		data = data,
	}, maxWait)

	if not done then
		return { ok = false, error = `Timed out waiting for Client '{op}' response` }
	end
	if not okInvoke or type(res) ~= "table" then
		return { ok = false, error = `Client '{op}' error: {tostring(res)}` }
	end
	ready = true
	return res
end

function PlaytestClientRelay.getClientLogs(data: any, timeoutSec: number?): { [string]: any }
	local res = PlaytestClientRelay.rpcClient("logs", data, timeoutSec or 6.0)
	if res and res.ok == true then
		return res
	end

	-- Fallback to Server's buffered client logs if Client hasn't joined yet or just disconnected
	local lvl = string.lower(tostring((type(data) == "table" and data.level) or "warn"))
	local maxItems = math.clamp(tonumber((type(data) == "table" and data.limit) or 30) or 30, 1, MAX_BUFFER)
	local needle = if type(data) == "table" and type(data.contains) == "string" and data.contains ~= ""
		then string.lower(data.contains)
		else nil
	local sinceTs = if type(data) == "table" and type(data.sinceTs) == "number" and data.sinceTs > 0
		then data.sinceTs
		else nil

	local buffered = PlaytestClientRelay.getBufferedLogs(sinceTs)
	local matched = {}
	for _, entry in buffered do
		local passLevel = if lvl == "error"
			then entry.level == "error"
			elseif lvl == "warn" then (entry.level == "warn" or entry.level == "error")
			else true
		if passLevel and (not needle or string.find(string.lower(tostring(entry.msg or "")), needle, 1, true)) then
			table.insert(matched, entry)
		end
	end

	local out = {}
	local startIdx = math.max(1, #matched - maxItems + 1)
	for i = startIdx, #matched do
		table.insert(out, matched[i])
	end

	if type(data) == "table" and data.clear == true then
		table.clear(allClientLogs)
		table.clear(pendingFlush)
		table.clear(seenLogKeys)
	end

	return {
		ok = true,
		level = lvl,
		totalBuffered = #buffered,
		totalMatched = #matched,
		truncated = #matched > #out,
		logs = out,
	}
end

function PlaytestClientRelay.runProbe(
	checkUi: boolean,
	collectLogs: boolean,
	sinceTs: number?,
	timeoutSec: number?
): { [string]: any }
	if not RunService:IsRunning() or not RunService:IsServer() then
		return { ok = false, error = "PlaytestClientRelay only runs in Playtest Server DataModel" }
	end
	if not started then
		PlaytestClientRelay.start(nil, nil)
	end
	if startError then
		return { ok = false, error = "Client relay init failed: " .. startError }
	end

	local maxWait = math.clamp(timeoutSec or 6.0, 1.0, 15.0)
	local deadline = os.clock() + maxWait

	-- Wait briefly for Client relay script to report ready and a Player to exist
	local readyDeadline = math.min(deadline, os.clock() + 4.0)
	local targetPlayer: Player? = if readyPlayer and readyPlayer.Parent == Players
		then readyPlayer
		else Players:GetPlayers()[1]
	while (not ready or not targetPlayer) and os.clock() < readyDeadline do
		task.wait(0.08)
		targetPlayer = if readyPlayer and readyPlayer.Parent == Players
			then readyPlayer
			else Players:GetPlayers()[1]
	end

	if not targetPlayer then
		return {
			ok = false,
			clientRelay = false,
			error = "No Player joined yet for Client relay probe",
			logs = PlaytestClientRelay.getBufferedLogs(sinceTs),
		}
	end

	local fn = probeFunc
	if not fn then
		return {
			ok = false,
			clientRelay = false,
			error = "Client relay RemoteFunction not available",
			logs = PlaytestClientRelay.getBufferedLogs(sinceTs),
		}
	end

	local remaining = math.max(0.5, deadline - os.clock())
	local done, invokeOk, invokeRes = invokeClientBounded(fn, targetPlayer, {
		checkUi = checkUi,
		collectLogs = collectLogs,
		sinceTs = sinceTs,
	}, remaining)

	if not done then
		return {
			ok = false,
			clientRelay = ready,
			error = "Timed out waiting for Client relay probe response",
			logs = PlaytestClientRelay.getBufferedLogs(sinceTs),
		}
	end

	if not invokeOk or type(invokeRes) ~= "table" then
		return {
			ok = false,
			clientRelay = ready,
			error = "Client relay probe error: " .. tostring(invokeRes),
			logs = PlaytestClientRelay.getBufferedLogs(sinceTs),
		}
	end

	ready = true
	if type(invokeRes.logs) == "table" then
		appendClientLogs(invokeRes.logs)
	end

	local mergedLogs = PlaytestClientRelay.getBufferedLogs(sinceTs)
	invokeRes.logs = mergedLogs
	invokeRes.clientRelay = true
	return invokeRes
end

function PlaytestClientRelay.stop()
	ready = false
	readyPlayer = nil
	pluginReady = false
	pluginPlayer = nil
	directHttpActive = false
	onDirectHttpCallback = nil
	started = false
	if logConn then
		pcall(function()
			logConn:Disconnect()
		end)
		logConn = nil
	end
	if activeFolder then
		local f = activeFolder
		activeFolder = nil
		pcall(function()
			f:Destroy()
		end)
	end
	logEvent = nil
	probeFunc = nil
	pluginRpcFunc = nil
end

return PlaytestClientRelay
