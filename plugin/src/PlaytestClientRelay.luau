--!strict
-- PlaytestClientRelay: bridges Client DataModel UI checks & LogService back to
-- the Playtest Server plugin via RemoteEvent/RemoteFunction + temporary
-- RunContext=Client Script. Avoids HttpService (which Roblox blocks in Client
-- DataModel during Play Solo) and requires zero loadstring.

local Players = game:GetService("Players")
local ReplicatedStorage = game:GetService("ReplicatedStorage")
local RunService = game:GetService("RunService")

local PlaytestClientRelay = {}

local FOLDER_NAME = "_PolarisPlaytestRelay"
local MAX_BUFFER = 400

local activeFolder: Folder? = nil
local logEvent: RemoteEvent? = nil
local probeFunc: RemoteFunction? = nil
local logConn: RBXScriptConnection? = nil
local ready = false
local readyPlayer: Player? = nil
local started = false
local startError: string? = nil

local allClientLogs: { { [string]: any } } = {}
local pendingFlush: { { [string]: any } } = {}
local seenLogKeys: { [string]: boolean } = {}

local CLIENT_RELAY_SOURCE = [==[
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
	local lvl = mapMessageType(messageType)
	if lvl then
		recordLog(lvl, message, os.time())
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

function PlaytestClientRelay.start(onReady: ((Player) -> ())?)
	if started then
		return
	end
	if not RunService:IsRunning() or not RunService:IsServer() then
		return
	end
	started = true
	ready = false
	readyPlayer = nil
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

		local relayScript = Instance.new("Script")
		relayScript.Name = "ClientRelay"
		relayScript.Archivable = false
		relayScript.RunContext = Enum.RunContext.Client
		relayScript.Source = CLIENT_RELAY_SOURCE
		relayScript.Enabled = true
		relayScript.Parent = folder

		logConn = ev.OnServerEvent:Connect(function(player: Player, kind: any, payload: any)
			if kind == "ready" then
				local wasReady = ready
				ready = true
				readyPlayer = player
				if not wasReady and onReady then
					task.spawn(onReady, player)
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
	end)

	if not ok then
		startError = tostring(err)
	end
end

function PlaytestClientRelay.isReady(): boolean
	return ready
end

function PlaytestClientRelay.getStartError(): string?
	return startError
end

function PlaytestClientRelay.waitForReady(timeoutSec: number): boolean
	if ready then
		return true
	end
	if not started then
		PlaytestClientRelay.start(nil)
	end
	local deadline = os.clock() + math.clamp(timeoutSec, 0.2, 15)
	while not ready and os.clock() < deadline do
		task.wait(0.05)
	end
	return ready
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
		PlaytestClientRelay.start(nil)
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

	-- Bounded timeout around InvokeClient so a disconnecting client can NEVER hang Server
	local done = false
	local invokeOk = false
	local invokeRes: any = nil

	task.spawn(function()
		local ok, res = pcall(function()
			return fn:InvokeClient(targetPlayer, {
				checkUi = checkUi,
				collectLogs = collectLogs,
				sinceTs = sinceTs,
			})
		end)
		invokeOk = ok
		invokeRes = res
		done = true
	end)

	while not done and os.clock() < deadline do
		task.wait(0.05)
	end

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
end

return PlaytestClientRelay
