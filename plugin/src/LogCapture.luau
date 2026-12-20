--!strict
local LogService = game:GetService("LogService")
local RunService = game:GetService("RunService")

local MAX_BUFFER = 250
local MAX_STACK_LINES = 6
local STACK_ATTACH_WINDOW_SEC = 0.4
local MAX_LOG_LINE_CHARS = 1000
local TRUNC_SUFFIX = "... <truncated>"
local MAX_LOG_PREFIX = MAX_LOG_LINE_CHARS - #TRUNC_SUFFIX

local function truncateLogLine(raw: string): string
	if #raw <= MAX_LOG_LINE_CHARS then
		return raw
	end
	return string.sub(raw, 1, MAX_LOG_PREFIX) .. TRUNC_SUFFIX
end

export type LogEntry = {
	seq: number,
	ts: number,
	lastTs: number?,
	count: number,
	level: string,
	msg: string,
	stack: string?,
	assetError: boolean?,
}

local buffer: { LogEntry } = {}
local byKey: { [string]: LogEntry } = {}
local started = false
local nextSeq = 0
local lastDrainedErrorSeq = 0
local lastFlushedPlaytestSeq = 0

-- Stack trace attachment state: Roblox emits MessageError followed by
-- MessageInfo lines ("Stack Begin", "Script '...', Line N", "Stack End").
local lastErrorEntry: LogEntry? = nil
local lastErrorClock = 0
local collectingStack = false
local pendingStackLines: { string } = {}

local function mapType(messageType: Enum.MessageType): string
	if messageType == Enum.MessageType.MessageError then
		return "error"
	elseif messageType == Enum.MessageType.MessageWarning then
		return "warn"
	elseif messageType == Enum.MessageType.MessageInfo then
		return "info"
	else
		return "output"
	end
end

local function isEngineAssetError(msg: string): boolean
	local low = string.lower(msg)
	if string.find(low, "unable to generate surfaceappearance", 1, true) then
		return true
	end
	if string.find(low, "asset type does not match requested type", 1, true) then
		return true
	end
	if string.find(low, "invalid contentid", 1, true) or string.find(low, "invalid content", 1, true) then
		return true
	end
	if string.find(low, "surfaceappearance", 1, true) then
		if
			string.find(low, "unable", 1, true)
			or string.find(low, "failed", 1, true)
			or string.find(low, "error", 1, true)
			or string.find(low, "invalid", 1, true)
			or string.find(low, "not match", 1, true)
		then
			return true
		end
	end
	if string.find(low, "contentid", 1, true) then
		if
			string.find(low, "invalid", 1, true)
			or string.find(low, "failed", 1, true)
			or string.find(low, "unable", 1, true)
			or string.find(low, "error", 1, true)
			or string.find(low, "not match", 1, true)
			or string.find(low, "mismatch", 1, true)
			or string.find(low, "denied", 1, true)
			or string.find(low, "403", 1, true)
			or string.find(low, "404", 1, true)
		then
			return true
		end
	end
	if
		string.find(low, "failed to load", 1, true)
		or string.find(low, "unable to download", 1, true)
		or string.find(low, "could not fetch", 1, true)
	then
		if
			string.find(low, "rbxassetid", 1, true)
			or string.find(low, "content", 1, true)
			or string.find(low, "surfaceappearance", 1, true)
			or string.find(low, "texture", 1, true)
			or string.find(low, "image", 1, true)
			or string.find(low, "decal", 1, true)
			or string.find(low, "mesh", 1, true)
			or string.find(low, "sound", 1, true)
			or string.find(low, "animation", 1, true)
		then
			return true
		end
	end
	return false
end

local function isPolarisInternal(msg: string): boolean
	return string.sub(msg, 1, 9) == "[Polaris]" or string.find(msg, "Polaris.Log", 1, true) ~= nil
end

local function makeKey(level: string, msg: string): string
	return level .. "\0" .. msg
end

local function touchEntry(entry: LogEntry, now: number)
	entry.count += 1
	entry.lastTs = now
	entry.seq = nextSeq
	-- Move to tail only if not already last (O(1) fast path for repeated spam)
	local n = #buffer
	if n > 0 and buffer[n] ~= entry then
		local idx = table.find(buffer, entry)
		if idx then
			table.remove(buffer, idx)
			table.insert(buffer, entry)
		end
	end
end

local function flushPendingStack()
	if lastErrorEntry and #pendingStackLines > 0 then
		local joined = table.concat(pendingStackLines, " | ")
		if #joined > 512 then
			joined = string.sub(joined, 1, 509) .. "..."
		end
		lastErrorEntry.stack = joined
	end
	collectingStack = false
	table.clear(pendingStackLines)
end

local LogCapture = {}

local function recordMessage(
	message: string,
	messageType: Enum.MessageType,
	tsOverride: number?,
	fromHistory: boolean?
)
	-- Truncate immediately before any string scanning/lowering so accidental
	-- recursive table prints (e.g. AssemblyRootPart) never bloat logs or stall Studio.
	local msg = truncateLogLine(message)
	local level = mapType(messageType)
	local assetErr = isEngineAssetError(msg)
	if assetErr and level ~= "error" then
		level = "error"
	end
	local clockNow = os.clock()

	-- Attach Roblox MessageInfo stack frames directly to the preceding MessageError
	-- so drainRecentErrors / drainForDaemon never lose line numbers or call stacks.
	if not fromHistory and level == "info" and lastErrorEntry and (clockNow - lastErrorClock) <= STACK_ATTACH_WINDOW_SEC then
		local trimmed = string.match(msg, "^%s*(.-)%s*$") or msg
		if trimmed == "Stack Begin" then
			collectingStack = true
			table.clear(pendingStackLines)
			return
		elseif collectingStack then
			if trimmed == "Stack End" then
				flushPendingStack()
				return
			end
			if #pendingStackLines < MAX_STACK_LINES and trimmed ~= "" then
				table.insert(pendingStackLines, trimmed)
			end
			return
		end
	elseif not fromHistory and collectingStack then
		flushPendingStack()
	end

	local now = if tsOverride and tsOverride > 0 then math.floor(tsOverride) else math.floor(os.time())

	local key = makeKey(level, msg)
	local existing = byKey[key]
	if existing then
		if fromHistory then
			if now > (existing.lastTs or existing.ts) then
				existing.lastTs = now
			end
			if assetErr then
				existing.assetError = true
			end
			return
		end
		nextSeq += 1
		touchEntry(existing, now)
		if assetErr then
			existing.assetError = true
		end
		if level == "error" then
			lastErrorEntry = existing
			lastErrorClock = clockNow
			collectingStack = false
			table.clear(pendingStackLines)
		end
		return
	end

	nextSeq += 1
	local entry: LogEntry = {
		seq = nextSeq,
		ts = now,
		count = 1,
		level = level,
		msg = msg,
		assetError = if assetErr then true else nil,
	}
	byKey[key] = entry
	table.insert(buffer, entry)
	if #buffer > MAX_BUFFER then
		local evicted = table.remove(buffer, 1)
		if evicted then
			local evictedKey = makeKey(evicted.level, evicted.msg)
			if byKey[evictedKey] == evicted then
				byKey[evictedKey] = nil
			end
			if lastErrorEntry == evicted then
				lastErrorEntry = nil
				collectingStack = false
			end
		end
	end

	if not fromHistory and level == "error" then
		lastErrorEntry = entry
		lastErrorClock = clockNow
		collectingStack = false
		table.clear(pendingStackLines)
	end
end

function LogCapture.ingestLogHistory(sinceTs: number?)
	local ok, history = pcall(function()
		return LogService:GetLogHistory()
	end)
	if not ok or type(history) ~= "table" then
		return
	end
	local minTs = sinceTs or 0
	for _, item in history do
		if type(item) == "table" and type(item.message) == "string" and item.message ~= "" then
			local itemTs = tonumber(item.timestamp) or 0
			if minTs <= 0 or itemTs >= minTs then
				local safeMsg = truncateLogLine(item.message)
				if not isPolarisInternal(safeMsg) then
					local mType = item.messageType or Enum.MessageType.MessageOutput
					local lvl = mapType(mType)
					if lvl == "error" or lvl == "warn" or isEngineAssetError(safeMsg) then
						recordMessage(safeMsg, mType, if itemTs > 0 then itemTs else nil, true)
					end
				end
			end
		end
	end
end

function LogCapture.start()
	if started then
		return
	end
	started = true

	pcall(function()
		LogService.MessageOut:Connect(function(message: string, messageType: Enum.MessageType)
			recordMessage(message, messageType, nil, false)
		end)
	end)

	-- In Playtest, immediately backfill any early startup/asset errors emitted before plugin init
	if RunService:IsRunning() then
		LogCapture.ingestLogHistory(math.max(0, math.floor(os.time()) - 4))
	end
end

local function serializeEntry(entry: LogEntry): { [string]: any }
	local item: { [string]: any } = {
		ts = entry.lastTs or entry.ts,
		level = entry.level,
		msg = entry.msg,
	}
	if entry.count > 1 then
		item.count = entry.count
	end
	if entry.stack and entry.stack ~= "" then
		item.stack = entry.stack
	end
	if entry.assetError then
		item.assetError = true
	end
	return item
end

function LogCapture.drainRecentErrors(limit: number?): { { [string]: any } }
	LogCapture.start()
	if collectingStack then
		flushPendingStack()
	end
	local maxItems = math.clamp(limit or 5, 1, 20)
	local recent: { LogEntry } = {}
	for _, entry in buffer do
		if entry.level == "error" and entry.seq > lastDrainedErrorSeq then
			table.insert(recent, entry)
		end
	end
	lastDrainedErrorSeq = nextSeq
	local out: { { [string]: any } } = {}
	local startIdx = math.max(1, #recent - maxItems + 1)
	for i = startIdx, #recent do
		table.insert(out, serializeEntry(recent[i]))
	end
	return out
end

--- Drains warn/error entries since the last daemon flush (used by Playtest bridge
--- so server/client errors survive after Playtest stops).
function LogCapture.drainForDaemon(limit: number?): { { [string]: any } }
	LogCapture.start()
	if collectingStack then
		flushPendingStack()
	end
	local maxItems = math.clamp(limit or 50, 1, MAX_BUFFER)
	local pending: { LogEntry } = {}
	for _, entry in buffer do
		if (entry.level == "error" or entry.level == "warn") and entry.seq > lastFlushedPlaytestSeq then
			table.insert(pending, entry)
		end
	end
	lastFlushedPlaytestSeq = nextSeq
	local out: { { [string]: any } } = {}
	local startIdx = math.max(1, #pending - maxItems + 1)
	for i = startIdx, #pending do
		table.insert(out, serializeEntry(pending[i]))
	end
	return out
end

function LogCapture.summary(limit: number?): { [string]: any }
	LogCapture.start()
	if collectingStack then
		flushPendingStack()
	end
	local maxItems = math.clamp(limit or 8, 1, 30)
	local errCount = 0
	local warnCount = 0
	local top: { LogEntry } = {}
	for _, entry in buffer do
		if entry.level == "error" then
			errCount += entry.count
			table.insert(top, entry)
		elseif entry.level == "warn" then
			warnCount += entry.count
			table.insert(top, entry)
		end
	end
	local recent: { { [string]: any } } = {}
	local startIdx = math.max(1, #top - maxItems + 1)
	for i = startIdx, #top do
		table.insert(recent, serializeEntry(top[i]))
	end
	return {
		errors = errCount,
		warns = warnCount,
		recent = recent,
	}
end

function LogCapture.query(
	level: string?,
	limit: number?,
	contains: string?,
	clear: boolean?,
	sinceTs: number?,
	includeHistory: boolean?
): { [string]: any }
	LogCapture.start()
	if includeHistory == true then
		LogCapture.ingestLogHistory(sinceTs)
	end
	if collectingStack then
		flushPendingStack()
	end

	local lvl = string.lower(level or "warn")
	local maxItems = math.clamp(limit or 30, 1, MAX_BUFFER)
	local needle = if type(contains) == "string" and contains ~= "" then string.lower(contains) else nil
	local minTs = if type(sinceTs) == "number" and sinceTs > 0 then sinceTs else nil

	local matched: { LogEntry } = {}
	for _, entry in buffer do
		local passLevel = if lvl == "error"
			then entry.level == "error"
			elseif lvl == "warn" then (entry.level == "warn" or entry.level == "error")
			else true

		local entryTs = entry.lastTs or entry.ts
		local passTime = if minTs then entryTs >= minTs else true

		if passLevel and passTime then
			local haystack = if entry.stack then (entry.msg .. "\n" .. entry.stack) else entry.msg
			if not needle or string.find(string.lower(haystack), needle, 1, true) then
				table.insert(matched, entry)
			end
		end
	end

	local totalMatched = #matched
	local out: { { [string]: any } } = {}
	local startIdx = math.max(1, totalMatched - maxItems + 1)
	for i = startIdx, totalMatched do
		table.insert(out, serializeEntry(matched[i]))
	end

	local totalBuffered = #buffer
	if clear == true then
		table.clear(buffer)
		table.clear(byKey)
		lastErrorEntry = nil
		collectingStack = false
		table.clear(pendingStackLines)
		lastDrainedErrorSeq = nextSeq
		lastFlushedPlaytestSeq = nextSeq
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

return LogCapture
