--!strict
local LogService = game:GetService("LogService")
local RunService = game:GetService("RunService")

local Polaris = script:FindFirstAncestor("Polaris")

local Log = require(Polaris.Log)
local recording = require(Polaris.Helpers.recording)

type ExecutorImpl = {
	__index: ExecutorImpl,
	new: () -> Executor,
	execute: (
		self: Executor,
		code: string,
		requestId: string?,
		mode: string?,
		client: any?,
		rollback: boolean?,
		timeoutMs: number?
	) -> (),
	executeSync: (
		self: Executor,
		code: string,
		mode: string?,
		rollback: boolean?,
		timeoutMs: number?
	) -> { [string]: any },
}

type Executor = typeof(setmetatable(
	{} :: {
		thread: thread?,
		busy: boolean,
		busyStartedAt: number,
	},
	{} :: ExecutorImpl
))

local execModuleCounter = 0

local function formatArgs(...: any): string
	local parts = {}
	for i = 1, select("#", ...) do
		parts[i] = tostring(select(i, ...))
	end
	return table.concat(parts, "\t")
end

local function compileCode(code: string, execMode: string): (((...any) -> ...any)?, boolean, string?, string?, ModuleScript?)
	-- Stage 1: Try native loadstring() safely inside pcall so "loadstring() is not available"
	-- in Playtest (LoadStringEnabled = false or Client DM) NEVER throws uncaught.
	local loadstringErr: string? = nil
	if type(loadstring) == "function" then
		local lsOk, fnOrErr, compileErr = pcall(loadstring, code)
		if lsOk then
			if type(fnOrErr) == "function" then
				return fnOrErr, false, nil, nil, nil
			end
			return nil, false, tostring(compileErr or fnOrErr or "loadstring did not return a function"), "LUAU_SYNTAX_ERROR", nil
		else
			loadstringErr = tostring(fnOrErr)
		end
	else
		loadstringErr = "loadstring() is not available"
	end

	-- Stage 2: Native ModuleScript Luau compilation fallback (requires PluginSecurity,
	-- works in Playtest Server with LoadStringEnabled = false and Playtest Client without loadstring).
	execModuleCounter += 1
	local modName = `__PolarisExec_{execModuleCounter}_{math.floor(os.clock() * 100000)}`
	local mod: ModuleScript? = nil
	local createOk, createErr = pcall(function()
		local m = Instance.new("ModuleScript")
		m.Name = modName
		m.Archivable = false
		-- Keep line 1 aligned with user code so error line numbers match 1:1.
		m.Source = "return function(print, warn, ...) " .. code .. "\nend"
		m.Parent = script
		mod = m
	end)

	if not createOk or not mod then
		local detail = tostring(createErr or "failed to create temporary ModuleScript")
		return nil,
			false,
			`{loadstringErr or "loadstring() is not available"} in '{execMode}' mode (ModuleScript fallback failed: {detail})`,
			"LOADSTRING_DISABLED",
			nil
	end

	-- Capture exact Luau compiler diagnostic from LogService if require(mod) fails to compile.
	local capturedCompileLog: string? = nil
	local logConn: RBXScriptConnection? = nil
	pcall(function()
		logConn = LogService.MessageOut:Connect(function(msg: string, msgType: Enum.MessageType)
			if
				msgType == Enum.MessageType.MessageError
				and not capturedCompileLog
				and string.find(msg, modName, 1, true) ~= nil
			then
				capturedCompileLog = msg
			end
		end)
	end)

	local reqOk, factoryOrErr = pcall(require, mod :: ModuleScript)

	if logConn then
		pcall(function()
			logConn:Disconnect()
		end)
		logConn = nil
	end

	if reqOk and type(factoryOrErr) == "function" then
		return factoryOrErr, true, nil, nil, mod
	end

	pcall(function()
		if mod then
			mod:Destroy()
		end
	end)

	local errDetail = capturedCompileLog or tostring(factoryOrErr or "ModuleScript compilation failed")
	return nil, false, errDetail, "LUAU_COMPILE_ERROR", nil
end

local MAX_LOG_ENTRIES = 250
local MAX_TABLE_ENTRIES = 200
local MAX_TOTAL_NODES = 1500
local MAX_STRING_BYTES = 8192

local function sanitizeValue(value: any, seen: { [any]: boolean }?, depth: number?, budget: { n: number }?): any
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
			return string.sub(value, 1, MAX_STRING_BYTES) .. `... <truncated {#value - MAX_STRING_BYTES} bytes>`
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
		local visited = seen or {}
		if visited[value] then
			return "<cycle>"
		end
		visited[value] = true

		local out: { [any]: any } = {}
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
				out[limit + 1] = `<truncated {count - limit} items>`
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

local Executor: ExecutorImpl = {} :: ExecutorImpl
Executor.__index = Executor

function Executor.new()
	return setmetatable({
		thread = nil,
		busy = false,
		busyStartedAt = 0,
	}, Executor)
end

function Executor:execute(code, requestId, mode, client, rollback, timeoutMs)
	local execMode = mode or "edit"

	-- Second line of defense inside Studio: block `edit` execution while Playtest runs
	if execMode == "edit" and RunService:IsRunning() then
		if requestId and client then
			client
				:sendExecResult({
					requestId = requestId,
					ok = false,
					errorCode = "IN_PLAY_MODE",
					result = nil,
					logs = {},
					error = "Cannot execute 'edit' mode code while Studio is in Playtest",
					traceback = nil,
					mode = execMode,
					durationMs = 0,
				})
				:catch(function() end)
		end
		return
	end

	if self.busy then
		local elapsed = math.floor((os.clock() - self.busyStartedAt) * 10) / 10
		if requestId and client then
			client
				:sendExecResult({
					requestId = requestId,
					ok = false,
					errorCode = "EXEC_BUSY",
					result = nil,
					logs = {},
					error = `Studio Executor is currently busy running a previous script ({elapsed}s elapsed); wait for it to finish before starting another exec`,
					traceback = nil,
					mode = execMode,
					durationMs = 0,
				})
				:catch(function() end)
		end
		return
	end

	local finished = false
	local started = os.clock()
	self.busy = true
	self.busyStartedAt = started
	local logs: { { level: string, message: string } } = {}
	local timeoutSec = math.clamp((tonumber(timeoutMs) or 15000) / 1000, 1, 300)
	local execThread: thread? = nil
	local watchdogThread: thread? = nil
	local tempModule: ModuleScript? = nil

	local function cleanupTempModule()
		if tempModule then
			local m = tempModule
			tempModule = nil
			pcall(function()
				m:Destroy()
			end)
		end
	end

	local function finish(payload: { [string]: any })
		if finished then
			return
		end
		finished = true
		self.busy = false
		cleanupTempModule()
		if watchdogThread then
			pcall(task.cancel, watchdogThread)
			watchdogThread = nil
		end
		if self.thread == execThread then
			self.thread = nil
		end
		if requestId and client then
			client:sendExecResult(payload):catch(function(err)
				Log.warn("Failed to report exec result:", err)
			end)
		end
	end

	watchdogThread = task.delay(timeoutSec, function()
		if finished then
			return
		end
		if execThread then
			pcall(task.cancel, execThread)
		end
		local durationMs = math.floor((os.clock() - started) * 1000)
		Log.warn(`Execution timed out after {timeoutSec}s and was cancelled`)
		finish({
			requestId = requestId,
			ok = false,
			errorCode = "EXEC_TIMEOUT",
			result = nil,
			logs = logs,
			error = `Execution timed out after {timeoutSec}s (cancelled coroutine in Studio; pass --timeout <sec> up to 300s for long-running scripts)`,
			traceback = nil,
			mode = execMode,
			durationMs = durationMs,
		})
	end)

	execThread = task.spawn(function()
		self.thread = coroutine.running()
		local ok = false
		local returnValue: any = nil
		local errorCode: string? = nil
		local errorMsg: string? = nil
		local traceback: string? = nil

		-- Outer pcall guarantees NO internal error (e.g. loadstring disabled,
		-- getfenv restriction, sanitizer error) can ever skip finish() and hang until timeout.
		local outerOk, outerErr = pcall(function()
			local fn, isModuleFactory, compileErr, compileErrCode, createdMod = compileCode(code, execMode)
			tempModule = createdMod

			if not fn then
				errorCode = compileErrCode or "LUAU_COMPILE_ERROR"
				errorMsg = tostring(compileErr or "Failed to compile Luau code")
				Log.error("Code compile error:", errorMsg)
				return
			end

			-- Capture print/warn into structured logs while preserving normal Studio output
			local droppedLogs = 0
			local function recordLog(level: string, msg: string)
				if #logs < MAX_LOG_ENTRIES then
					if #msg > 1000 then
						msg = string.sub(msg, 1, 985) .. "... <truncated>"
					end
					table.insert(logs, { level = level, message = msg })
				else
					droppedLogs += 1
				end
			end

			local capturedPrint = function(...: any)
				recordLog("print", formatArgs(...))
				print(...)
			end
			local capturedWarn = function(...: any)
				recordLog("warn", formatArgs(...))
				warn(...)
			end

			if not isModuleFactory then
				local baseEnv = getfenv(0)
				local env = setmetatable({
					print = capturedPrint,
					warn = capturedWarn,
				}, {
					__index = baseEnv,
					__newindex = baseEnv,
				})
				pcall(setfenv, fn, env)
			end

			local capturedErr: any = nil
			local capturedTrace: string? = nil
			local success = false
			local res: any = nil

			local function invokeTarget()
				if isModuleFactory then
					return (fn :: any)(capturedPrint, capturedWarn)
				end
				return (fn :: any)()
			end

			local function runFn()
				success, res = xpcall(invokeTarget, function(err)
					capturedErr = tostring(err)
					capturedTrace = debug.traceback(tostring(err), 2)
					return capturedErr
				end)
			end

			if execMode == "edit" then
				recording.run("Polaris: Execute", runFn, rollback == true)
			else
				runFn()
			end

			if success then
				ok = true
				returnValue = sanitizeValue(res)
				Log.trace("Executed code successfully")
			else
				ok = false
				errorMsg = capturedErr or tostring(res)
				traceback = capturedTrace
				Log.warn("Failed to execute code:", errorMsg)
			end

			if droppedLogs > 0 then
				table.insert(logs, {
					level = "warn",
					message = `<truncated {droppedLogs} additional log lines>`,
				})
			end
		end)

		if not outerOk then
			ok = false
			local msg = tostring(outerErr)
			if string.find(string.lower(msg), "loadstring", 1, true) ~= nil then
				errorCode = "LOADSTRING_DISABLED"
			else
				errorCode = errorCode or "EXEC_INTERNAL_ERROR"
			end
			errorMsg = msg
			Log.error("Executor internal error:", msg)
		end

		local durationMs = math.floor((os.clock() - started) * 1000)

		finish({
			requestId = requestId,
			ok = ok,
			errorCode = errorCode,
			result = returnValue,
			logs = logs,
			error = errorMsg,
			traceback = traceback,
			mode = execMode,
			durationMs = durationMs,
		})
	end)
	self.thread = execThread
end

function Executor:executeSync(code, mode, rollback, timeoutMs)
	local done = false
	local capturedPayload: { [string]: any }? = nil
	local proxyClient = {
		sendExecResult = function(_self: any, payload: { [string]: any })
			capturedPayload = payload
			done = true
			return {
				catch = function() end,
			}
		end,
	}

	self:execute(code, "__sync__", mode, proxyClient, rollback, timeoutMs)

	local maxWait = math.clamp((tonumber(timeoutMs) or 15000) / 1000, 1, 300) + 1.5
	local deadline = os.clock() + maxWait
	while not done and os.clock() < deadline do
		task.wait(0.02)
	end

	if capturedPayload then
		capturedPayload.requestId = nil
		return capturedPayload
	end

	return {
		ok = false,
		errorCode = "EXEC_TIMEOUT",
		result = nil,
		logs = {},
		error = `Execution timed out in '{mode or "client"}' mode`,
		traceback = nil,
		mode = mode or "client",
		durationMs = math.floor(maxWait * 1000),
	}
end

return Executor
