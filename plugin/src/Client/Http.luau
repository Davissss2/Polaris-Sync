local HttpService = game:GetService("HttpService")

local Polaris = script:FindFirstAncestor("Polaris")

local Promise = require(Polaris.Packages.Promise)
local MsgPack = require(Polaris.Lib.MsgPack)
local Config = require(Polaris.Config)

local Error = require(script.Parent.Error)

type Response = {
	Body: string,
	Headers: { [string]: string },
	StatusCode: number,
	StatusMessage: string,
	Success: boolean,
	decode: () -> { [string]: any },
}

local function methodify(response: { [string]: any }): any
	return setmetatable(response, {
		__index = {
			decode = function(self)
				return MsgPack.decode(self.Body)
			end,
		},
	})
end

local function getHeaders(): { [string]: string }
	local headers = {
		["Content-Type"] = "application/msgpack",
	}

	-- The token is optional, servers started without `--secure` accept clients
	-- without it. Wrapped because Config may not be loaded yet on first use
	local ok, token = pcall(function()
		return Config:get("Token")
	end)

	if ok and type(token) == "string" and token ~= "" then
		headers.Authorization = "Bearer " .. token
	end

	return headers
end

local function request(
	method: string,
	url: string,
	body: { [string]: any }?,
	timeoutSeconds: number?
): Promise.TypedPromise<Response>
	return Promise.new(function(resolve, reject)
		local settled = false
		local timerThread: thread? = nil

		if timeoutSeconds and timeoutSeconds > 0 then
			timerThread = task.delay(timeoutSeconds, function()
				if not settled then
					settled = true
					reject(Error.new(Error.Timedout))
				end
			end)
		end

		task.spawn(function()
			local success, response = pcall(function()
				return HttpService:RequestAsync({
					Url = url,
					Method = method,
					Headers = getHeaders(),
					Body = body and MsgPack.encode(body) or nil,
				})
			end)

			if settled then
				return
			end
			settled = true
			if timerThread then
				pcall(task.cancel, timerThread)
			end

			if success then
				if response.Success then
					resolve(methodify(response))
				else
					reject(Error.fromResponse(response))
				end
			else
				reject(Error.fromMessage(response))
			end
		end)
	end)
end

local function requestJson(
	method: string,
	url: string,
	body: { [string]: any }?,
	timeoutSeconds: number?
): Promise.TypedPromise<Response>
	return Promise.new(function(resolve, reject)
		local settled = false
		local timerThread: thread? = nil

		if timeoutSeconds and timeoutSeconds > 0 then
			timerThread = task.delay(timeoutSeconds, function()
				if not settled then
					settled = true
					reject(Error.new(Error.Timedout))
				end
			end)
		end

		task.spawn(function()
			local headers = getHeaders()
			headers["Content-Type"] = "application/json"

			local success, response = pcall(function()
				return HttpService:RequestAsync({
					Url = url,
					Method = method,
					Headers = headers,
					Body = body and HttpService:JSONEncode(body) or nil,
				})
			end)

			if settled then
				return
			end
			settled = true
			if timerThread then
				pcall(task.cancel, timerThread)
			end

			if success then
				if response.Success then
					resolve(setmetatable(response, {
						__index = {
							decode = function(self)
								return HttpService:JSONDecode(self.Body)
							end,
						},
					}))
				else
					reject(Error.fromResponse(response))
				end
			else
				reject(Error.fromMessage(response))
			end
		end)
	end)
end

local Http = {}

function Http.get(url: string, timeoutSeconds: number?)
	return request("GET", url, nil, timeoutSeconds)
end

function Http.getJson(url: string, timeoutSeconds: number?)
	return requestJson("GET", url, nil, timeoutSeconds)
end

function Http.post(url: string, body: { [string]: any }?, timeoutSeconds: number?)
	return request("POST", url, body, timeoutSeconds)
end

function Http.postJson(url: string, body: { [string]: any }?, timeoutSeconds: number?)
	return requestJson("POST", url, body, timeoutSeconds)
end

return Http
