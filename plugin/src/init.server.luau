--!strict
local RunService = game:GetService("RunService")

local Config = require(script.Config)
local Log = require(script.Log)

Config.load()
Log.__setLevel(Config:get("LogLevel"))

-- During Playtest, register BOTH `server` and `client` bridges with the Polaris daemon.
-- In Roblox Studio Play Solo, HttpService is usually blocked in the Client DataModel, so:
--   1. Client DataModel plugin tries direct HTTP first; when blocked, it attaches to
--      ReplicatedStorage._PolarisPlaytestRelay.PluginRpcFunc (keeping PluginSecurity for
--      ModuleScript exec, StudioQuery, and LogCapture).
--   2. Server DataModel plugin subscribes `role="server"` AND bridges `role="client"` to the
--      daemon via PlaytestClientRelay (using PluginRpcFunc when Client plugin is loaded, or
--      ClientRelay + replicated temporary ModuleScript when Studio skips plugins on Client).
if RunService:IsRunning() then
	local Players = game:GetService("Players")
	local ReplicatedStorage = game:GetService("ReplicatedStorage")

	local Client = require(script.Client)
	local Executor = require(script.Executor)
	local LogCapture = require(script.LogCapture)
	local StudioQuery = require(script.StudioQuery)

	local host = Config:get("Host")
	local preferredPort = Config:get("Port")
	local https = Config:get("Https")

	local function resolvePlaytestClient(fastTimeout: number?): any?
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
		local matched, preferredFallback, fallback, remoteTarget = probeBatch(fastPorts, fastTimeout or 2.5)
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
			local m, pf, fb, rt = probeBatch(chunk, fastTimeout or 1.5)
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

	-- CLIENT DATAMODEL IN PLAY SOLO
	if RunService:IsClient() and not RunService:IsServer() then
		LogCapture.start()

		local executor = Executor.new()
		local running = true
		local activeClient: any = nil

		plugin.Unloading:Connect(function()
			running = false
			if activeClient then
				local finalLogs = LogCapture.drainForDaemon(80)
				if #finalLogs > 0 then
					pcall(function()
						activeClient:sendPlaytestLogs("client", finalLogs, false):expect()
					end)
				end
				if activeClient.isSubscribed then
					pcall(function()
						activeClient:unsubscribe()
					end)
				end
			end
		end)

		local function attachRelayPluginBridge()
			local folder = ReplicatedStorage:WaitForChild("_PolarisPlaytestRelay", 30)
			if not running or not folder then
				return
			end
			local logEv = folder:WaitForChild("LogEvent", 15)
			local rpcFn = folder:WaitForChild("PluginRpcFunc", 15)
			if not running or not logEv or not logEv:IsA("RemoteEvent") or not rpcFn or not rpcFn:IsA("RemoteFunction") then
				return
			end

			rpcFn.OnClientInvoke = function(req: any)
				if type(req) ~= "table" then
					return { ok = false, error = "Invalid client plugin RPC payload" }
				end
				local op = req.op
				local data = req.data or {}
				if op == "exec" then
					return executor:executeSync(tostring(req.code or ""), "client", false, req.timeoutMs)
				elseif op == "tree" then
					local qOk, payload = pcall(StudioQuery.buildTree, data)
					return if qOk then payload else { ok = false, error = tostring(payload) }
				elseif op == "inspect" then
					local qOk, payload = pcall(StudioQuery.inspect, data)
					return if qOk then payload else { ok = false, error = tostring(payload) }
				elseif op == "logs" then
					local qOk, payload = pcall(
						LogCapture.query,
						data.level,
						data.limit,
						data.contains,
						data.clear,
						data.sinceTs,
						data.includeHistory
					)
					return if qOk then payload else { ok = false, error = tostring(payload) }
				elseif op == "search" then
					local qOk, payload = pcall(StudioQuery.search, data)
					return if qOk then payload else { ok = false, error = tostring(payload) }
				elseif op == "setProps" then
					local qOk, payload = pcall(StudioQuery.setProps, data, false)
					return if qOk then payload else { ok = false, error = tostring(payload) }
				elseif op == "diagnose" then
					local qOk, payload = pcall(StudioQuery.diagnose, data)
					return if qOk then payload else { ok = false, error = tostring(payload) }
				elseif op == "raycastAudit" then
					local qOk, payload = pcall(StudioQuery.raycastAudit, data)
					return if qOk then payload else { ok = false, error = tostring(payload) }
				elseif op == "aabbOverlap" then
					local qOk, payload = pcall(StudioQuery.aabbOverlap, data)
					return if qOk then payload else { ok = false, error = tostring(payload) }
				end
				return { ok = false, error = `Unsupported client plugin RPC op: {tostring(op)}` }
			end

			pcall(function()
				logEv:FireServer("pluginReady", {
					player = if Players.LocalPlayer then Players.LocalPlayer.Name else nil,
				})
			end)
		end

		task.spawn(function()
			-- Attempt fast direct HTTP first; if Roblox blocks HttpService on Client DM
			-- (standard Play Solo), attach to Server's PlaytestClientRelay.PluginRpcFunc.
			local directClient = resolvePlaytestClient(1.2)
			local directSubscribed = false
			if directClient and running then
				local subOk = pcall(function()
					directClient:subscribe("client", nil):expect()
				end)
				if subOk then
					directSubscribed = true
				end
			end

			if not directSubscribed then
				attachRelayPluginBridge()
				return
			end

			activeClient = directClient

			-- Tell Server plugin that Client connected directly via HTTP so Server skips proxy role="client"
			task.spawn(function()
				local folder = ReplicatedStorage:WaitForChild("_PolarisPlaytestRelay", 10)
				local ev = folder and folder:WaitForChild("LogEvent", 5)
				if ev and ev:IsA("RemoteEvent") then
					pcall(function()
						ev:FireServer("directHttp", { clientId = directClient.clientId })
					end)
				end
			end)

			local function ensureClientSubscribed(): boolean
				if not running or not directClient then
					return false
				end
				local fresh = Client.new(directClient.host, directClient.port, directClient.https)
				local ok = pcall(function()
					fresh:subscribe("client", nil):expect()
				end)
				if ok then
					directClient = fresh
					activeClient = fresh
					return true
				end
				return false
			end

			task.spawn(function()
				while running do
					task.wait(3)
					if not running or not directClient then
						break
					end
					local hbOk, hbErr = pcall(function()
						directClient:sendHeartbeat("client", true, nil, true):expect()
					end)
					if not hbOk then
						local msg = if type(hbErr) == "table" and hbErr.message then hbErr.message else tostring(hbErr)
						if
							string.find(msg, "410", 1, true) ~= nil
							or string.find(msg, "401", 1, true) ~= nil
							or string.find(msg, "Not subscribed", 1, true) ~= nil
							or string.find(msg, "reconnect", 1, true) ~= nil
						then
							ensureClientSubscribed()
						end
					end
				end
			end)

			task.spawn(function()
				while running do
					task.wait(0.8)
					if not running or not directClient or not directClient.isSubscribed then
						continue
					end
					local batch = LogCapture.drainForDaemon(60)
					if #batch > 0 then
						directClient:sendPlaytestLogs("client", batch, false):catch(function() end)
					end
				end
			end)

			while running do
				if not directClient or not directClient.isSubscribed then
					if not ensureClientSubscribed() then
						task.wait(0.8)
						continue
					end
				end

				local readOk, message = pcall(function()
					return directClient:read():expect()
				end)
				if not readOk then
					local msg = if type(message) == "table" and message.message then message.message else tostring(message)
					if
						string.find(msg, "401", 1, true) ~= nil
						or string.find(msg, "410", 1, true) ~= nil
						or string.find(msg, "Not subscribed", 1, true) ~= nil
					then
						ensureClientSubscribed()
					end
					task.wait(0.5)
					continue
				end

				if message then
					local kind = next(message)
					local data = kind and message[kind]
					if kind == "ExecuteCode" and data then
						executor:execute(data.code, data.requestId, "client", directClient, data.rollback, data.timeoutMs)
					elseif kind == "TreeRequest" and data then
						task.spawn(function()
							local qOk, payload = pcall(StudioQuery.buildTree, data)
							directClient:sendRpcResult(
								data.requestId,
								if qOk then payload else { ok = false, error = tostring(payload) }
							):catch(function() end)
						end)
					elseif kind == "InspectInstanceRequest" and data then
						task.spawn(function()
							local qOk, payload = pcall(StudioQuery.inspect, data)
							directClient:sendRpcResult(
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
							directClient:sendRpcResult(
								data.requestId,
								if qOk then payload else { ok = false, error = tostring(payload) }
							):catch(function() end)
						end)
					elseif kind == "SearchRequest" and data then
						task.spawn(function()
							local qOk, payload = pcall(StudioQuery.search, data)
							directClient:sendRpcResult(
								data.requestId,
								if qOk then payload else { ok = false, error = tostring(payload) }
							):catch(function() end)
						end)
					elseif kind == "SetPropsRequest" and data then
						task.spawn(function()
							local qOk, payload = pcall(StudioQuery.setProps, data, false)
							directClient:sendRpcResult(
								data.requestId,
								if qOk then payload else { ok = false, error = tostring(payload) }
							):catch(function() end)
						end)
					elseif kind == "DiagnoseRequest" and data then
						task.spawn(function()
							local qOk, payload = pcall(StudioQuery.diagnose, data)
							directClient:sendRpcResult(
								data.requestId,
								if qOk then payload else { ok = false, error = tostring(payload) }
							):catch(function() end)
						end)
					elseif kind == "RaycastAuditRequest" and data then
						task.spawn(function()
							local qOk, payload = pcall(StudioQuery.raycastAudit, data)
							directClient:sendRpcResult(
								data.requestId,
								if qOk then payload else { ok = false, error = tostring(payload) }
							):catch(function() end)
						end)
					elseif kind == "AabbOverlapRequest" and data then
						task.spawn(function()
							local qOk, payload = pcall(StudioQuery.aabbOverlap, data)
							directClient:sendRpcResult(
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

	if not RunService:IsServer() then
		return
	end

	-- SERVER DATAMODEL IN PLAYTEST (handles role="server" + bridges role="client")
	local PlaytestClientRelay = require(script.PlaytestClientRelay)

	LogCapture.start()

	local role = "server"
	local executor = Executor.new()
	local running = true
	local activeClient: any = nil
	local activeClientBridge: any = nil
	local clientBridgeStarted = false
	local clientBridgeRunning = false

	local function stopClientProxyBridge()
		clientBridgeRunning = false
		if activeClientBridge then
			local b = activeClientBridge
			activeClientBridge = nil
			if b.isSubscribed then
				pcall(function()
					b:unsubscribe()
				end)
			end
		end
	end

	local function startClientProxyBridge(serverClientRef: any)
		if clientBridgeStarted or not running or PlaytestClientRelay.isDirectHttpActive() then
			return
		end
		clientBridgeStarted = true
		clientBridgeRunning = true

		task.spawn(function()
			local function makeDistinctClient(): any
				local c = Client.new(serverClientRef.host, serverClientRef.port, serverClientRef.https)
				if c.clientId == serverClientRef.clientId then
					c.clientId = (c.clientId % 999999999) + 1
				end
				return c
			end

			local bridge: any = nil
			local subscribed = false
			local attempt = 0

			while running and clientBridgeRunning and not PlaytestClientRelay.isDirectHttpActive() and not subscribed do
				attempt += 1
				bridge = makeDistinctClient()
				local ok = pcall(function()
					bridge:subscribe("client", nil):expect()
				end)
				if ok then
					subscribed = true
					break
				end
				if running and clientBridgeRunning then
					task.wait(math.min(0.35 * attempt, 1.5))
				end
			end

			if not subscribed or not bridge or not running or not clientBridgeRunning or PlaytestClientRelay.isDirectHttpActive() then
				if subscribed and bridge and bridge.isSubscribed then
					pcall(function()
						bridge:unsubscribe()
					end)
				end
				return
			end

			activeClientBridge = bridge

			local function ensureBridgeSubscribed(): boolean
				if not running or not clientBridgeRunning or PlaytestClientRelay.isDirectHttpActive() then
					return false
				end
				local fresh = makeDistinctClient()
				local ok = pcall(function()
					fresh:subscribe("client", nil):expect()
				end)
				if ok then
					bridge = fresh
					activeClientBridge = fresh
					return true
				end
				return false
			end

			-- Heartbeat keeps role="client" alive in Queue alongside role="server"
			task.spawn(function()
				while running and clientBridgeRunning and not PlaytestClientRelay.isDirectHttpActive() do
					task.wait(3)
					if not running or not clientBridgeRunning or not bridge then
						break
					end
					local hbOk, hbErr = pcall(function()
						bridge:sendHeartbeat("client", true, nil, PlaytestClientRelay.isReady()):expect()
					end)
					if not hbOk then
						local msg = if type(hbErr) == "table" and hbErr.message then hbErr.message else tostring(hbErr)
						if
							string.find(msg, "410", 1, true) ~= nil
							or string.find(msg, "401", 1, true) ~= nil
							or string.find(msg, "Not subscribed", 1, true) ~= nil
							or string.find(msg, "reconnect", 1, true) ~= nil
						then
							ensureBridgeSubscribed()
						end
					end
				end
			end)

			while running and clientBridgeRunning and not PlaytestClientRelay.isDirectHttpActive() do
				if not bridge or not bridge.isSubscribed then
					if not ensureBridgeSubscribed() then
						task.wait(0.8)
						continue
					end
				end

				local readOk, message = pcall(function()
					return bridge:read():expect()
				end)

				if not readOk then
					local msg = if type(message) == "table" and message.message then message.message else tostring(message)
					if
						string.find(msg, "401", 1, true) ~= nil
						or string.find(msg, "410", 1, true) ~= nil
						or string.find(msg, "Not subscribed", 1, true) ~= nil
					then
						ensureBridgeSubscribed()
					end
					task.wait(0.5)
					continue
				end

				if message then
					local kind = next(message)
					local data = kind and message[kind]
					if kind == "ExecuteCode" and data then
						task.spawn(function()
							local payload = PlaytestClientRelay.execClient(tostring(data.code or ""), data.timeoutMs)
							payload.requestId = data.requestId
							payload.mode = "client"
							if data.requestId and bridge then
								bridge:sendExecResult(payload):catch(function() end)
							end
						end)
					elseif kind == "GetLogsRequest" and data then
						task.spawn(function()
							local qOk, payload = pcall(PlaytestClientRelay.getClientLogs, data, 8.0)
							bridge:sendRpcResult(
								data.requestId,
								if qOk then payload else { ok = false, error = tostring(payload) }
							):catch(function() end)
						end)
					elseif kind == "TreeRequest" and data then
						task.spawn(function()
							local qOk, payload = pcall(PlaytestClientRelay.rpcClient, "tree", data, 10.0)
							bridge:sendRpcResult(
								data.requestId,
								if qOk then payload else { ok = false, error = tostring(payload) }
							):catch(function() end)
						end)
					elseif kind == "InspectInstanceRequest" and data then
						task.spawn(function()
							local qOk, payload = pcall(PlaytestClientRelay.rpcClient, "inspect", data, 10.0)
							bridge:sendRpcResult(
								data.requestId,
								if qOk then payload else { ok = false, error = tostring(payload) }
							):catch(function() end)
						end)
					elseif kind == "SearchRequest" and data then
						task.spawn(function()
							local qOk, payload = pcall(PlaytestClientRelay.rpcClient, "search", data, 10.0)
							bridge:sendRpcResult(
								data.requestId,
								if qOk then payload else { ok = false, error = tostring(payload) }
							):catch(function() end)
						end)
					elseif kind == "SetPropsRequest" and data then
						task.spawn(function()
							local qOk, payload = pcall(PlaytestClientRelay.rpcClient, "setProps", data, 10.0)
							bridge:sendRpcResult(
								data.requestId,
								if qOk then payload else { ok = false, error = tostring(payload) }
							):catch(function() end)
						end)
					elseif kind == "DiagnoseRequest" and data then
						task.spawn(function()
							local qOk, payload = pcall(PlaytestClientRelay.rpcClient, "diagnose", data, 15.0)
							bridge:sendRpcResult(
								data.requestId,
								if qOk then payload else { ok = false, error = tostring(payload) }
							):catch(function() end)
						end)
					elseif kind == "RaycastAuditRequest" and data then
						task.spawn(function()
							local qOk, payload = pcall(PlaytestClientRelay.rpcClient, "raycastAudit", data, 15.0)
							bridge:sendRpcResult(
								data.requestId,
								if qOk then payload else { ok = false, error = tostring(payload) }
							):catch(function() end)
						end)
					elseif kind == "AabbOverlapRequest" and data then
						task.spawn(function()
							local qOk, payload = pcall(PlaytestClientRelay.rpcClient, "aabbOverlap", data, 15.0)
							bridge:sendRpcResult(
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
	end

	-- Mount Client relay immediately so early Client warnings/errors and ready
	-- signal are captured from frame 0 while the Server bridge connects.
	PlaytestClientRelay.start(function()
		if running and activeClient and activeClient.isSubscribed then
			activeClient:sendHeartbeat(role, true, nil, true):catch(function() end)
			startClientProxyBridge(activeClient)
		end
	end, function()
		stopClientProxyBridge()
	end)

	plugin.Unloading:Connect(function()
		running = false
		stopClientProxyBridge()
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

		-- In Play Solo (IsRunMode() == false) or once a Client relay is ready,
		-- immediately expose role="client" on the daemon so polaris_logs/tree/exec(mode="client") work.
		local isRunMode = false
		pcall(function()
			isRunMode = RunService:IsRunMode()
		end)
		if (not isRunMode or PlaytestClientRelay.isReady()) and not PlaytestClientRelay.isDirectHttpActive() then
			startClientProxyBridge(client)
		end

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
