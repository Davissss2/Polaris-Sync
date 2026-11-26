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
	local client = Client.new(Config:get("Host"), Config:get("Port"), Config:get("Https"))
	local executor = Executor.new()
	local running = true

	plugin.Unloading:Connect(function()
		running = false
		if client.isSubscribed then
			pcall(function()
				client:unsubscribe()
			end)
		end
	end)

	task.spawn(function()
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
