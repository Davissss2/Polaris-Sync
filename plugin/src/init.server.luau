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

	local role = if RunService:IsServer() then "server" else "client"
	local host = Config:get("Host")
	local preferredPort = Config:get("Port")
	local https = Config:get("Https")
	local executor = Executor.new()
	local running = true
	local activeClient: any = nil

	plugin.Unloading:Connect(function()
		running = false
		if activeClient and activeClient.isSubscribed then
			pcall(function()
				activeClient:unsubscribe()
			end)
		end
	end)

	local function resolvePlaytestClient(): any?
		-- Try configured port first, then scan 8000..8010 so Playtest bridges
		-- find servers started with workspace polaris.toml ports (e.g. :8003).
		local candidates = { preferredPort }
		for p = 8000, 8010 do
			if p ~= preferredPort then
				table.insert(candidates, p)
			end
		end

		local probeHost = if host == "localhost" then "127.0.0.1" else host
		local fallbackClient: any = nil
		local remoteTarget: any = nil
		for _, port in candidates do
			local probe = Client.new(probeHost, port, https)
			local ok, details = pcall(function()
				return probe:fetchDetails(2.5):expect()
			end)
			if ok and details then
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
						return probe
					end
					if not fallbackClient then
						fallbackClient = probe
					end
				end
			end
		end

		if remoteTarget and type(remoteTarget.port) == "number" then
			local targetHost = if type(remoteTarget.host) == "string" and remoteTarget.host ~= ""
				then remoteTarget.host
				else host
			return Client.new(targetHost, remoteTarget.port, https)
		end

		return fallbackClient
	end

	task.spawn(function()
		local client = resolvePlaytestClient()
		if not client or not running then
			return
		end
		activeClient = client

		local ok = pcall(function()
			client:subscribe(role, false):expect()
		end)
		if not ok then
			return
		end

		while running and client.isSubscribed do
			local readOk, message = pcall(function()
				return client:read():expect()
			end)

			if not readOk then
				task.wait(2)
				continue
			end

			if message then
				local kind = next(message)
				local data = kind and message[kind]
				if kind == "ExecuteCode" and data then
					executor:execute(data.code, data.requestId, role, client)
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
