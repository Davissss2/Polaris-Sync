--!strict
local RunService = game:GetService("RunService")

local Config = require(script.Config)
local Log = require(script.Log)

Config.load()
Log.__setLevel(Config:get("LogLevel"))

-- During Playtest (Server or Client DataModel), start a lightweight execution
-- bridge so `polaris exec --mode server|client` works seamlessly and the daemon
-- knows Playtest is active without tearing down Edit sync.
if RunService:IsRunning() then
	local Client = require(script.Client)
	local Executor = require(script.Executor)
	local LogCapture = require(script.LogCapture)
	local StudioQuery = require(script.StudioQuery)

	LogCapture.start()

	local role = if RunService:IsServer() then "server" else "client"
	local host = Config:get("Host")
	local preferredPort = Config:get("Port")
	local https = Config:get("Https")
	local executor = Executor.new()
	local running = true
	local activeClient: any = nil

	plugin.Unloading:Connect(function()
		running = false
		if activeClient then
			local finalLogs = LogCapture.drainForDaemon(80)
			if #finalLogs > 0 then
				pcall(function()
					activeClient:sendPlaytestLogs(role, finalLogs, false):expect()
				end)
			end
			if activeClient.isSubscribed then
				pcall(function()
					activeClient:unsubscribe()
				end)
			end
		end
	end)

	local function resolvePlaytestClient(): any?
		-- Fast-path: probe preferredPort (and :8000 if different) first over 127.0.0.1
		-- to avoid Windows WinInet closed-port queue starvation during Playtest start.
		local probeHost = if host == "localhost" then "127.0.0.1" else host

		local function probeBatch(ports: { number }, timeoutSec: number): (any?, any?, any?)
			local results: { [number]: { probe: any, details: any } } = {}
			local remaining = #ports
			for idx, port in ports do
				task.spawn(function()
					local probe = Client.new(probeHost, port, https)
					local ok, details = pcall(function()
						return probe:fetchDetails(timeoutSec):expect()
					end)
					if ok and details then
						results[idx] = { probe = probe, details = details }
					end
					remaining -= 1
				end)
			end

			local deadline = os.clock() + timeoutSec + 0.15
			while remaining > 0 and os.clock() < deadline do
				task.wait(0.03)
			end

			local matched: any = nil
			local fallback: any = nil
			local remoteTarget: any = nil

			for idx = 1, #ports do
				local item = results[idx]
				if item then
					local port = ports[idx]
					local details = item.details
					if type(details.pluginTarget) == "table" and type(details.pluginTarget.port) == "number" then
						if not remoteTarget or (details.pluginTarget.nonce or 0) > (remoteTarget.nonce or 0) then
							remoteTarget = details.pluginTarget
						end
					end
					if not details.redirectOnly then
						local placeMatch = details.placeIds ~= nil
							and game.PlaceId ~= 0
							and table.find(details.placeIds, game.PlaceId) ~= nil
						local gameMatch = details.gameId ~= nil
							and game.GameId ~= 0
							and details.gameId == game.GameId
						if placeMatch or gameMatch or port == preferredPort then
							matched = item.probe
							break
						end
						if not fallback then
							fallback = item.probe
						end
					end
				end
			end

			return matched, fallback, remoteTarget
		end

		local fastPorts = { preferredPort }
		if preferredPort ~= 8000 then
			table.insert(fastPorts, 8000)
		end

		local matched, fallback, remoteTarget = probeBatch(fastPorts, 0.7)
		if matched then
			return matched
		end
		if remoteTarget and type(remoteTarget.port) == "number" then
			local targetHost = if type(remoteTarget.host) == "string" and remoteTarget.host ~= ""
				then remoteTarget.host
				else probeHost
			return Client.new(targetHost, remoteTarget.port, https)
		end

		-- Bounded fallback scan (max 3 concurrent) only if fast-path missed
		local extraPorts: { number } = {}
		for p = 8001, 8010 do
			if p ~= preferredPort then
				table.insert(extraPorts, p)
			end
		end
		for i = 1, #extraPorts, 3 do
			local chunk = {}
			for j = i, math.min(i + 2, #extraPorts) do
				table.insert(chunk, extraPorts[j])
			end
			local m, fb, rt = probeBatch(chunk, 0.55)
			if m then
				return m
			end
			if fb and not fallback then
				fallback = fb
			end
			if rt and (not remoteTarget or (rt.nonce or 0) > (remoteTarget.nonce or 0)) then
				remoteTarget = rt
			end
		end

		if remoteTarget and type(remoteTarget.port) == "number" then
			local targetHost = if type(remoteTarget.host) == "string" and remoteTarget.host ~= ""
				then remoteTarget.host
				else probeHost
			return Client.new(targetHost, remoteTarget.port, https)
		end

		return fallback
	end

	task.spawn(function()
		local client: any = nil
		local subscribed = false

		-- Retry up to 4 times on heavy maps where Client DataModel stalls briefly during MeshPart load
		for attempt = 1, 4 do
			if not running then
				return
			end
			client = resolvePlaytestClient()
			if client and running then
				local ok = pcall(function()
					client:subscribe(role, false):expect()
				end)
				if ok then
					subscribed = true
					break
				end
			end
			if attempt < 4 then
				task.wait(0.5 * attempt)
			end
		end

		if not subscribed or not client or not running then
			return
		end
		activeClient = client

		-- Reset previous playtest log buffer when Server DataModel starts a new run,
		-- then periodically flush warn/error logs to the daemon so they survive Playtest stop.
		if role == "server" then
			client:sendPlaytestLogs(role, {}, true):catch(function() end)
		end
		task.spawn(function()
			while running and client.isSubscribed do
				task.wait(0.8)
				if not running then
					break
				end
				local batch = LogCapture.drainForDaemon(60)
				if #batch > 0 then
					client:sendPlaytestLogs(role, batch, false):catch(function() end)
				end
			end
		end)

		while running and client.isSubscribed do
			local readOk, message = pcall(function()
				return client:read():expect()
			end)

			if not readOk then
				task.wait(1)
				continue
			end

			if message then
				local kind = next(message)
				local data = kind and message[kind]
				if kind == "ExecuteCode" and data then
					executor:execute(data.code, data.requestId, role, client, data.rollback, data.timeoutMs)
				elseif kind == "TreeRequest" and data then
					task.spawn(function()
						local qOk, payload = pcall(StudioQuery.buildTree, data)
						client:sendRpcResult(
							data.requestId,
							if qOk then payload else { ok = false, error = tostring(payload) }
						):catch(function() end)
					end)
				elseif kind == "InspectInstanceRequest" and data then
					task.spawn(function()
						local qOk, payload = pcall(StudioQuery.inspect, data)
						client:sendRpcResult(
							data.requestId,
							if qOk then payload else { ok = false, error = tostring(payload) }
						):catch(function() end)
					end)
				elseif kind == "GetLogsRequest" and data then
					task.spawn(function()
						local qOk, payload = pcall(
							LogCapture.query,
							data.level,
							data.limit,
							data.contains,
							data.clear,
							data.sinceTs,
							data.includeHistory
						)
						client:sendRpcResult(
							data.requestId,
							if qOk then payload else { ok = false, error = tostring(payload) }
						):catch(function() end)
					end)
				elseif kind == "SearchRequest" and data then
					task.spawn(function()
						local qOk, payload = pcall(StudioQuery.search, data)
						client:sendRpcResult(
							data.requestId,
							if qOk then payload else { ok = false, error = tostring(payload) }
						):catch(function() end)
					end)
				elseif kind == "SetPropsRequest" and data then
					task.spawn(function()
						local qOk, payload = pcall(StudioQuery.setProps, data, false)
						client:sendRpcResult(
							data.requestId,
							if qOk then payload else { ok = false, error = tostring(payload) }
						):catch(function() end)
					end)
				elseif kind == "DiagnoseRequest" and data then
					task.spawn(function()
						local qOk, payload = pcall(StudioQuery.diagnose, data)
						client:sendRpcResult(
							data.requestId,
							if qOk then payload else { ok = false, error = tostring(payload) }
						):catch(function() end)
					end)
				elseif kind == "SmokeProbeRequest" and data then
					task.spawn(function()
						local qOk, payload = pcall(StudioQuery.smokeProbe, data)
						client:sendRpcResult(
							data.requestId,
							if qOk then payload else { ok = false, error = tostring(payload) }
						):catch(function() end)
					end)
				elseif kind == "ResolveAssetsRequest" and data then
					task.spawn(function()
						local qOk, payload = pcall(StudioQuery.resolveAssets, data, false)
						client:sendRpcResult(
							data.requestId,
							if qOk then payload else { ok = false, error = tostring(payload) }
						):catch(function() end)
					end)
				elseif kind == "Disconnect" then
					break
				end
			end
		end
	end)

	return
end

local App = require(script.App)

App.new()

Config:onChanged("LogLevel", function(level)
	Log.__setLevel(level)
end)
