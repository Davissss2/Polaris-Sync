local plugin = script:FindFirstAncestorWhichIsA("Plugin")

local Polaris = script:FindFirstAncestor("Polaris")

local Util = require(Polaris.Util)
local Log = require(Polaris.Log)
local Place = require(Polaris.Place)

export type Level = "Place" | "Game" | "Global"
export type Setting =
	"InitialSyncPriority"
	| "Host"
	| "Port"
	| "Token"
	| "AutoConnect"
	| "AutoConnectBound"
	| "AutoReconnect"
	| "LiveHydrate"
	| "KeepUnknowns"
	| "TwoWaySync"
	| "SyncbackProperties"
	| "OnlyCodeMode"
	| "OpenInEditor"
	| "Https"
	| "DiffLinesLimit"
	| "DisplayPrompts"
	| "ChangesThreshold"
	| "RemovalsThreshold"
	| "LogLevel"
	| "OverridePackages"

type Config = {
	__configs: { [Level]: { [Setting]: any } },
	__callbacks: { [Setting]: { (value: any) -> () } },
	load: () -> (),
	get: (self: Config, setting: Setting, level: Level?, exact: boolean?) -> any,
	getDefault: (self: Config, setting: Setting) -> any,
	set: (self: Config, setting: Setting, value: any, level: Level) -> (),
	restoreDefaults: (self: Config, level: Level) -> (),
	onChanged: (self: Config, setting: Setting, callback: (value: any) -> ()) -> () -> (),
}

local DEFAULTS = {
	-- Never auto-overwrite Studio with local disk on initial connect (Studio-first / explicit pull)
	InitialSyncPriority = "None",
	Host = "localhost",
	Port = 8000,
	Token = "",
	-- Auto-connect silently retries every 2s on startup and after Play <-> Edit
	-- transitions so the developer never needs to click Connect manually.
	AutoConnect = true,
	AutoConnectBound = true,
	AutoReconnect = true,
	LiveHydrate = true,
	-- Instances that only exist in Studio are kept instead of deleted, so the
	-- place can be edited by hand without the next sync wiping it
	KeepUnknowns = true,
	TwoWaySync = true,
	-- Needed to move, rename or resize a GUI in Studio and get it on the disk
	SyncbackProperties = true,
	OnlyCodeMode = false,
	OpenInEditor = false,
	Https = false,
	DiffLinesLimit = 3000,
	DisplayPrompts = "Never",
	ChangesThreshold = 5,
	RemovalsThreshold = 25,
	LogLevel = "Warn",
	OverridePackages = true,
}

local function computePlaceConfigKey(): string
	if game.PlaceId ~= 0 then
		return "PolarisConfigPlace_" .. game.PlaceId
	end
	local raw = tostring(Place.Name or "")
	local stripped = raw:gsub("%.rbxlx$", ""):gsub("%.rbxl$", "")
	local clean = stripped:lower():gsub("[^%w_%-]", "_")
	if clean ~= "" and clean ~= "place1" and clean ~= "baseplate" then
		return "PolarisConfigLocal_" .. clean
	end
	return "PolarisConfigPlace_0"
end

local CONFIGS_ORDERED = { "Place", "Game", "Global" }
local CONFIGS = {
	Place = computePlaceConfigKey(),
	Game = "PolarisConfigGame_" .. game.GameId,
	Global = "PolarisConfigGlobal",
}

local Config: Config = {
	__configs = {},
	__callbacks = {},
} :: Config

function Config.load()
	for level, config in CONFIGS do
		config = plugin:GetSetting(config)

		if config and type(config) == "table" then
			Config.__configs[level] = config
		else
			Config.__configs[level] = {}
		end
	end
end

function Config:get(setting, level, exact)
	local default = DEFAULTS[setting]
	local relevant = not level

	if default == nil then
		Log.error(`Setting '{setting}' does not exist!`)
	end

	if exact then
		return self.__configs[level][setting]
	end

	if level and level ~= "Global" then
		local index = table.find(CONFIGS_ORDERED, level)

		if not index then
			Log.error(`Config level '{level}' does not exist!`)
		end

		level = CONFIGS_ORDERED[index + 1]
	end

	for _, config in CONFIGS_ORDERED do
		if not relevant then
			if config == level then
				relevant = true
			else
				continue
			end
		end

		local value = self.__configs[config][setting]

		if value ~= nil then
			return value
		end
	end

	return default
end

function Config:getDefault(setting)
	local default = DEFAULTS[setting]

	if default == nil then
		Log.error(`Setting '{setting}' does not exist!`)
	end

	return default
end

function Config:set(setting, value, level)
	local default = DEFAULTS[setting]
	local config = self.__configs[level]

	if default == nil then
		Log.error(`Setting '{setting}' does not exist!`)
	end

	if value == config[setting] then
		return
	end

	value = Util.cast(value, type(default))
	-- Only drop a Place/Game override when it equals the value inherited from
	-- lower scopes; otherwise setting Place Port=8000 when Global Port=8004
	-- would fall through to Global instead of staying isolated to this Studio.
	local inherited = if level == "Global" then default else self:get(setting, level)
	config[setting] = if value == inherited then nil else value

	if self.__callbacks[setting] then
		for _, callback in self.__callbacks[setting] do
			callback(self:get(setting))
		end
	end

	if not next(config) then
		plugin:SetSetting(CONFIGS[level], nil)
	else
		plugin:SetSetting(CONFIGS[level], config)
	end
end

function Config:restoreDefaults(level)
	self.__configs[level] = {}

	for setting, _ in self.__configs[level] do
		if self.__callbacks[setting] then
			for _, callback in self.__callbacks[setting] do
				callback(self:getDefault(setting))
			end
		end
	end

	plugin:SetSetting(CONFIGS[level], nil)
end

function Config:onChanged(setting, callback)
	if not self.__callbacks[setting] then
		self.__callbacks[setting] = {}
	end

	local id = Util.generateGUID()
	self.__callbacks[setting][id] = callback

	return function()
		self.__callbacks[setting][id] = nil
	end
end

return Config
