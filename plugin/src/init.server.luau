--!strict
local RunService = game:GetService("RunService")

local Config = require(script.Config)
local Log = require(script.Log)

Config.load()
Log.__setLevel(Config:get("LogLevel"))

-- During Playtest, start the execution bridge ONLY in the Server DataModel.
-- In Roblox Studio Play Solo, HttpService is blocked in the Client DataModel,
-- so Server injects PlaytestClientRelay (RemoteEvent/RemoteFunction + temporary
-- RunContext=Client Script) to collect native uiCheck & client LogService logs.
if RunService:IsRunning() then
	if not RunService:IsServer() then
		return
	end

	local Client = require(script.Client)
	local Executor = require(script.Executor)
	local LogCapture = require(script.LogCapture)
	local PlaytestClientRelay = require(script.PlaytestClientRelay)
	local StudioQuery = require(script.StudioQuery)

	LogCapture.start()

	local role = "server"
	local host = Config:get("Host")
	local preferredPort = Config:get("Port")
	local https = Config:get("Https")
	local executor = Executor.new()
	local running = true
	local activeClient: any = nil

	-- Mount Client relay immediately so early Client warnings/errors and ready
	-- signal are captured from frame 0 while the Server bridge connects.
	PlaytestClientRelay.start(function()
		if running and activeClient and activeClient.isSubscribed then
			activeClient:sendHeartbeat(role, true, nil, true):catch(function() end)
		end
	end)

	plugin.Unloading:Connect(function()
		running = false
		if activeClient then
			local finalLogs = LogCapture.drainForDaemon(80)
			if #finalLogs > 0 then
				pcall(function()
					activeClient:sendPlaytestLogs(role, finalLogs, false):expect()
				end)
			end
			local finalClientLogs = PlaytestClientRelay.drainForDaemon(80)
			if #finalClientLogs > 0 then
				pcall(function()
					activeClient:sendPlaytestLogs("client", finalClientLogs, false):expect()
				end)
			end
			if activeClient.isSubscribed then
				pcall(function()
					activeClient:unsubscribe()
				end)
			end
		end
		PlaytestClientRelay.stop()
	end)

	local function resolvePlaytestClient(): any?
		-- Always use "localhost" for loopback: Roblox Studio 0.751+ blocks raw loopback IPs
		-- (127.0.0.1 / ::1) with "Request to private/reserved IP addresses is not allowed".
		local probeHost = if host == "127.0.0.1" or host == "::1" or host == "[::1]" then "localhost" else host

		local function probeBatch(ports: { number }, timeoutSec: number): (any?, any?, any?, any?)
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
			local preferredFallback: any = nil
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
						if placeMatch or gameMatch then
							matched = item.probe
							break
						end
						if port == preferredPort and not preferredFallback then
							preferredFallback = item.probe
						elseif not fallback then
							fallback = item.probe
						end
					end
				end
			end

			return matched, preferredFallback, fallback, remoteTarget
		end

		local fastPorts = { preferredPort }
		if preferredPort ~= 8000 then
			table.insert(fastPorts, 8000)
		end

		-- Generous probe timeouts (2.5s / 1.5s) prevent heavy Team Create Client
		-- frame hitches during MeshPart replication from causing false timeouts.
		local hasPublishedIds = game.PlaceId ~= 0 or game.GameId ~= 0
		local matched, preferredFallback, fallback, remoteTarget = probeBatch(fastPorts, 2.5)
		if matched then
			return matched
		end
		if not hasPublishedIds and preferredFallback then
			return preferredFallback
		end
		if remoteTarget and type(remoteTarget.port) == "number" then
			local targetHost = if type(remoteTarget.host) == "string" and remoteTarget.host ~= ""
				then remoteTarget.host
				else probeHost
			return Client.new(targetHost, remoteTarget.port, https)
		end

		-- Bounded fallback scan (max 3 concurrent) to find an exact placeId/gameId match
		-- across multi-daemon setups before falling back to preferredPort.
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
			local m, pf, fb, rt = probeBatch(chunk, 1.5)
			if m then
				return m
			end
			if pf and not preferredFallback then
				preferredFallback = pf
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

		return preferredFallback or fallback
	end

	task.spawn(function()
		local client: any = nil
		local subscribed = false
		local attempt = 0

		-- Keep retrying until Playtest ends so heavy Team Create Client DataModels
		-- that take 10-25s to finish initial replication still register reliably.
		while running and not subscribed do
			attempt += 1
			client = resolvePlaytestClient()
			if client and running then
				local ok = pcall(function()
					client:subscribe(role, nil):expect()
				end)
				if ok then
					subscribed = true
					break
				end
			end
			if running then
				task.wait(math.min(0.35 * attempt, 1.5))
			end
		end

		if not subscribed or not client or not running then
			return
		end
		activeClient = client

		local function ensurePlaytestSubscribed(): boolean
			if not running or not client then
				return false
			end
			local fresh = Client.new(client.host, client.port, client.https)
			local ok = pcall(function()
				fresh:subscribe(role, nil):expect()
			end)
			if ok then
				client = fresh
				activeClient = fresh
				return true
			end
			return false
		end

		-- Reset previous playtest log buffer when Server DataModel starts a new run,
		-- then periodically flush server + relayed client logs to the daemon.
		client:sendPlaytestLogs(role, {}, true):catch(function() end)
		if PlaytestClientRelay.isReady() then
			client:sendHeartbeat(role, true, nil, true):catch(function() end)
		end

		-- Periodic Playtest heartbeat keeps Server bridge & clientRelayReady state
		-- fresh and auto-resubscribes on HTTP 410 Gone.
		task.spawn(function()
			while running do
				task.wait(3)
				if not running or not client then
					break
				end
				local hbOk, hbErr = pcall(function()
					client:sendHeartbeat(role, true, nil, PlaytestClientRelay.isReady()):expect()
				end)
				if not hbOk then
					local msg = if type(hbErr) == "table" and hbErr.message then hbErr.message else tostring(hbErr)
					if
						string.find(msg, "410", 1, true) ~= nil
						or string.find(msg, "401", 1, true) ~= nil
						or string.find(msg, "Not subscribed", 1, true) ~= nil
						or string.find(msg, "reconnect", 1, true) ~= nil
					then
						ensurePlaytestSubscribed()
					end
				end
			end
		end)

		task.spawn(function()
			while running do
				task.wait(0.8)
				if not running or not client then
					break
				end
				if not client.isSubscribed then
					continue
				end
				local batch = LogCapture.drainForDaemon(60)
				if #batch > 0 then
					client:sendPlaytestLogs(role, batch, false):catch(function() end)
				end
				local cliBatch = PlaytestClientRelay.drainForDaemon(60)
				if #cliBatch > 0 then
					client:sendPlaytestLogs("client", cliBatch, false):catch(function() end)
				end
			end
		end)

		while running do
			if not client or not client.isSubscribed then
				if not ensurePlaytestSubscribed() then
					task.wait(0.8)
					continue
				end
			end

			local readOk, message = pcall(function()
				return client:read():expect()
			end)

			if not readOk then
				local msg = if type(message) == "table" and message.message then message.message else tostring(message)
				if
					string.find(msg, "401", 1, true) ~= nil
					or string.find(msg, "410", 1, true) ~= nil
					or string.find(msg, "Not subscribed", 1, true) ~= nil
				then
					ensurePlaytestSubscribed()
				end
				task.wait(0.5)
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
				elseif kind == "InstallMeshRequest" and data then
					task.spawn(function()
						local qOk, payload = pcall(StudioQuery.installMesh, data, false)
						client:sendRpcResult(
							data.requestId,
							if qOk then payload else { ok = false, error = tostring(payload) }
						):catch(function() end)
					end)
				elseif kind == "RaycastAuditRequest" and data then
					task.spawn(function()
						local qOk, payload = pcall(StudioQuery.raycastAudit, data)
						client:sendRpcResult(
							data.requestId,
							if qOk then payload else { ok = false, error = tostring(payload) }
						):catch(function() end)
					end)
				elseif kind == "AabbOverlapRequest" and data then
					task.spawn(function()
						local qOk, payload = pcall(StudioQuery.aabbOverlap, data)
						client:sendRpcResult(
							data.requestId,
							if qOk then payload else { ok = false, error = tostring(payload) }
						):catch(function() end)
					end)
				elseif kind == "ApplyLightingRequest" and data then
					task.spawn(function()
						local qOk, payload = pcall(StudioQuery.applyLighting, data, false)
						client:sendRpcResult(
							data.requestId,
							if qOk then payload else { ok = false, error = tostring(payload) }
						):catch(function() end)
					end)
				elseif kind == "TerrainSplineRequest" and data then
					task.spawn(function()
						local qOk, payload = pcall(StudioQuery.terrainSpline, data, false)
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
