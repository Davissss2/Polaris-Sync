local HttpService = game:GetService("HttpService")

local Polaris = script:FindFirstAncestor("Polaris")

local Promise = require(Polaris.Packages.Promise)

local Types = require(Polaris.Types)
local Place = require(Polaris.Place)
local Log = require(Polaris.Log)

local Http = require(script.Http)
local Error = require(script.Error)

local function generateId(): number
	return math.floor(math.random() * 10 ^ 9)
end

local Client = {}
Client.__index = Client

function Client.new(host: string, port: number, https: boolean)
	local self = setmetatable({}, Client)
	-- Roblox Studio 0.751+ blocks raw loopback IPs (127.0.0.1 / ::1) with
	-- "Request to private/reserved IP addresses is not allowed", while allowing "localhost".
	local safeHost = if host == "127.0.0.1" or host == "::1" or host == "[::1]" then "localhost" else host

	self.isSubscribed = false
	self.clientId = generateId()
	self.placeName = Place.Name
	self.host = safeHost
	self.port = port
	self.https = https

	return self
end

function Client:getUrl(endpoint: string?): string
	local protocol = self.https and "https" or "http"
	return `{protocol}://{self.host}:{self.port}/{endpoint or ""}`
end

function Client:fetchDetails(timeoutSeconds: number?): Promise.TypedPromise<Types.Project>
	Log.trace("Client request: details")

	local encodedName = HttpService:UrlEncode(self.placeName or "")
	local url = self:getUrl(`details?placeId={game.PlaceId}&gameId={game.GameId}&placeName={encodedName}`)

	return Http.get(url, timeoutSeconds or 2.5):andThen(function(response)
		return response:decode()
	end)
end

function Client:subscribe(role: string?, teamCreate: boolean?): Promise.Promise
	Log.trace("Client request: subscribe")

	local url = self:getUrl("subscribe")
	local body: { [string]: any } = {
		clientId = self.clientId,
		name = self.placeName,
		-- The server refuses a project bound to another place, so the mistake
		-- cannot be applied even if someone accepts the prompt by hand
		placeId = game.PlaceId,
		gameId = game.GameId,
		role = role or "edit",
	}
	if type(teamCreate) == "boolean" then
		body.teamCreate = teamCreate
	end

	return Http.post(url, body, 6)
		:andThen(function()
			self.isSubscribed = true
		end)
		:catch(function(err)
			if err == Error.Unknown then
				return Promise.reject(Error.new(Error.AlreadySubscribed, self.clientId))
			else
				return Promise.reject(err)
			end
		end)
end

function Client:unsubscribe(): Promise.Promise
	Log.trace("Client request: unsubscribe")

	local url = self:getUrl("unsubscribe")

	return Http.post(url, {
		clientId = self.clientId,
	})
		:andThen(function()
			self.isSubscribed = false
		end)
		:catch(function(err)
			if err == Error.Unknown then
				return Promise.reject(Error.new(Error.NotSubscribed, self.clientId))
			else
				return Promise.reject(err)
			end
		end)
end

function Client:getSnapshot(instance: Types.Ref?): Promise.TypedPromise<Types.AddedSnapshot>
	Log.trace("Client request: snapshot")

	local url = self:getUrl("snapshot")

	return Http.post(url, {
		clientId = self.clientId,
		instance = instance or buffer.create(16),
	}):andThen(function(response)
		return response:decode()
	end)
end

function Client:read(): Promise.TypedPromise<Types.Message>
	Log.trace("Client request: read")

	local url = self:getUrl("read")

	return Promise.new(function(resolve, reject)
		local function attempt()
			Http.post(url, {
				clientId = self.clientId,
			})
				:andThen(function(response)
					resolve(response:decode())
				end)
				:catch(function(err)
					-- The server answers an empty message once its long poll expires,
					-- so a timeout only means that nothing changed yet. Deferring the
					-- retry keeps the stack flat during long sessions
					if err == Error.Timedout then
						task.defer(attempt)
					else
						reject(err)
					end
				end)
		end

		attempt()
	end)
end

function Client:write(changes: Types.Changes, force: boolean?): Promise.Promise
	Log.trace("Client request: write")

	local url = self:getUrl("write")

	return Http.post(url, {
		clientId = self.clientId,
		changes = changes,
		force = force == true,
	})
end

function Client:announceConsent(kind: string, message: string): Promise.Promise
	Log.trace("Client request: consent")

	local url = self:getUrl("consent")

	return Http.post(url, {
		clientId = self.clientId,
		kind = kind,
		message = message,
	})
end

function Client:readConsent(): Promise.TypedPromise<string?>
	Log.trace("Client request: consent read")

	local url = self:getUrl("consent/read")

	return Http.post(url, {
		clientId = self.clientId,
	}):andThen(function(response)
		local reply = response:decode()

		return reply and reply.decision or nil
	end)
end

function Client:clearConsent(): Promise.Promise
	Log.trace("Client request: consent clear")

	local url = self:getUrl("consent/clear")

	return Http.post(url, {
		clientId = self.clientId,
	})
end

function Client:open(instance: Types.Ref, line: number): Promise.Promise
	Log.trace("Client request: open")

	local url = self:getUrl("open")

	return Http.post(url, {
		clientId = self.clientId,
		instance = instance,
		line = line,
	})
end

function Client:sendExecResult(payload: { [string]: any }): Promise.Promise
	Log.trace("Client request: exec/result")

	local url = self:getUrl("exec/result")
	payload.clientId = self.clientId

	return Http.postJson(url, payload)
end

function Client:sendRpcResult(requestId: string, payload: { [string]: any }): Promise.Promise
	Log.trace("Client request: rpc/result")

	local url = self:getUrl("rpc/result")
	payload.clientId = self.clientId
	payload.requestId = requestId

	return Http.postJson(url, payload)
end

function Client:sendSnapshotResult(requestId: string, ok: boolean, snapshot: any?, err: string?): Promise.Promise
	Log.trace("Client request: rpc/snapshot-result")

	local url = self:getUrl("rpc/snapshot-result")

	return Http.post(url, {
		clientId = self.clientId,
		requestId = requestId,
		ok = ok,
		snapshot = snapshot,
		error = err,
	})
end

function Client:sendHeartbeat(
	mode: string,
	inPlaytest: boolean,
	teamCreate: boolean?,
	clientRelayReady: boolean?
): Promise.Promise
	local url = self:getUrl("heartbeat")
	local body: { [string]: any } = {
		clientId = self.clientId,
		mode = mode,
		inPlaytest = inPlaytest,
		placeId = game.PlaceId,
		gameId = game.GameId,
	}
	if type(teamCreate) == "boolean" then
		body.teamCreate = teamCreate
	end
	if type(clientRelayReady) == "boolean" then
		body.clientRelayReady = clientRelayReady
	end

	return Http.postJson(url, body, 5)
end

function Client:sendPlaytestLogs(role: string, entries: { { [string]: any } }, clearFirst: boolean?): Promise.Promise
	local url = self:getUrl("logs/ingest")

	return Http.postJson(url, {
		clientId = self.clientId,
		role = role,
		clear = clearFirst == true,
		entries = entries,
	}, 3)
end

function Client:forcePush(validate: boolean?): Promise.TypedPromise<{ [string]: any }>
	local url = self:getUrl("push")

	return Http.postJson(url, {
		forceFull = true,
		validate = validate ~= false,
		mode = "edit",
		timeoutMs = 15000,
	}, 20):andThen(function(response)
		return response:decode()
	end)
end

return Client
