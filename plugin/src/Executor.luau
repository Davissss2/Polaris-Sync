--!strict
local RunService = game:GetService("RunService")

local Polaris = script:FindFirstAncestor("Polaris")

local Log = require(Polaris.Log)

local setWaypoint = require(Polaris.Helpers.setWaypoint)

type ExecutorImpl = {
	__index: ExecutorImpl,
	new: () -> Executor,
	execute: (self: Executor, code: string, requestId: string?, mode: string?, client: any?) -> (),
}

type Executor = typeof(setmetatable(
	{} :: {
		thread: thread?,
	},
	{} :: ExecutorImpl
))

local function formatArgs(...: any): string
	local parts = {}
	for i = 1, select("#", ...) do
		parts[i] = tostring(select(i, ...))
	end
	return table.concat(parts, "\t")
end

local function sanitizeValue(value: any, seen: { [any]: boolean }?, depth: number?): any
	local d = depth or 0
	if d > 8 then
		return tostring(value)
	end

	local t = typeof(value)
	if t == "nil" or t == "boolean" or t == "string" then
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
			for i = 1, count do
				out[i] = sanitizeValue(value[i], visited, d + 1)
			end
		else
			for k, v in pairs(value) do
				out[tostring(k)] = sanitizeValue(v, visited, d + 1)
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
	}, Executor)
end

function Executor:execute(code, requestId, mode, client)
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

	self.thread = task.spawn(function()
		local started = os.clock()
		local logs: { { level: string, message: string } } = {}
		local ok = false
		local returnValue: any = nil
		local errorMsg: string? = nil
		local traceback: string? = nil

		local fn, compileErr = loadstring(code)
		if not fn then
			errorMsg = tostring(compileErr or "loadstring did not return a function")
			Log.error("Code compile error:", errorMsg)
		else
			-- Capture print/warn into structured logs while preserving normal Studio output
			local baseEnv = getfenv(0)
			local env = setmetatable({
				print = function(...: any)
					local msg = formatArgs(...)
					table.insert(logs, { level = "print", message = msg })
					print(...)
				end,
				warn = function(...: any)
					local msg = formatArgs(...)
					table.insert(logs, { level = "warn", message = msg })
					warn(...)
				end,
			}, {
				__index = baseEnv,
				__newindex = baseEnv,
			})
			pcall(setfenv, fn, env)

			if execMode == "edit" then
				setWaypoint("Execute")
			end

			local capturedErr: any = nil
			local capturedTrace: string? = nil

			local success, res = xpcall(fn, function(err)
				capturedErr = tostring(err)
				capturedTrace = debug.traceback(tostring(err), 2)
				return capturedErr
			end)

			if execMode == "edit" then
				setWaypoint("Execute")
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
		end

		local durationMs = math.floor((os.clock() - started) * 1000)

		if requestId and client then
			client
				:sendExecResult({
					requestId = requestId,
					ok = ok,
					result = returnValue,
					logs = logs,
					error = errorMsg,
					traceback = traceback,
					mode = execMode,
					durationMs = durationMs,
				})
				:catch(function(err)
					Log.warn("Failed to report exec result:", err)
				end)
		end

		self.thread = nil
	end)
end

return Executor
