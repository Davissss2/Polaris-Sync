local ScriptEditorService = game:GetService("ScriptEditorService")

local Polaris = script:FindFirstAncestor("Polaris")

local Promise = require(Polaris.Packages.Promise)

local Client = require(Polaris.Client)
local Config = require(Polaris.Config)
local Log = require(Polaris.Log)
local Place = require(Polaris.Place)
local Util = require(Polaris.Util)
local Types = require(Polaris.Types)
local Watcher = require(Polaris.Watcher)
local Executor = require(Polaris.Executor)
local SemVer = require(Polaris.SemVer)
local manifest = require(Polaris.manifest)
local equals = require(Polaris.Helpers.equals)
local Sha256 = require(Polaris.Lib.Sha256)
local LogCapture = require(Polaris.LogCapture)
local StudioQuery = require(Polaris.StudioQuery)

local Processor = require(script.Processor)
local Changes = require(script.Changes)
local Tree = require(script.Tree)
local Error = require(script.Error)

local SYNCBACK_RATE = 0.5
local SYNCBACK_DEBOUNCE = 0.1

local function normalizePlaceName(name: string?): string
	if type(name) ~= "string" then
		return ""
	end
	local s = name:match("^%s*(.-)%s*$") or ""
	s = s:gsub("%.rbxlx$", ""):gsub("%.rbxl$", "")
	return (s:match("^%s*(.-)%s*$") or ""):lower()
end

local function matchesTargetPlace(data: Types.SwitchServer, currentPort: number): boolean
	local hasScope = false

	if data.placeIds and #data.placeIds > 0 then
		hasScope = true
		if game.PlaceId == 0 or not table.find(data.placeIds, game.PlaceId) then
			return false
		end
	end

	if data.gameId and data.gameId ~= 0 then
		hasScope = true
		if game.GameId == 0 or data.gameId ~= game.GameId then
			return false
		end
	end

	if type(data.placeName) == "string" and data.placeName ~= "" then
		hasScope = true
		local expected = normalizePlaceName(data.placeName)
		local actual = normalizePlaceName(Place.Name)
		if
			expected ~= ""
			and (
				actual == ""
				or (
					actual ~= expected
					and not string.find(actual, expected, 1, true)
					and not string.find(expected, actual, 1, true)
				)
			)
		then
			return false
		end
	end

	if type(data.fromPort) == "number" then
		hasScope = true
		if data.fromPort ~= currentPort then
			return false
		end
	end

	-- Connected Studio windows never jump on unscoped non-forced broadcasts so
	-- opening a second Studio project cannot hijack an already-connected window.
	if not hasScope and data.force ~= true then
		return false
	end

	return true
end

local function parseCompileError(file: string, rawErr: any): { file: string, line: number, msg: string }
	local errStr = tostring(rawErr or "Luau compile error")
	local lineStr, cleanMsg = string.match(errStr, ":(%d+):%s*(.+)$")
	local lineNum = tonumber(lineStr) or 0
	local msg = cleanMsg or errStr
	return {
		file = file,
		line = lineNum,
		msg = msg,
	}
end

local Core = {
	Status = {
		Disconnected = 0,
		Connecting = 1,
		Connected = 2,
		Disconnecting = 3,
	},
}
Core.__index = Core

function Core.new(host: string?, port: string?)
	local self = setmetatable({}, Core)

	self.project = nil
	self.rootInstances = {}
	self.connections = {}
	self.status = 0
	self.lastSync = os.clock()
	self.teamCreate = (function()
		local ok, result = pcall(function()
			local RunService = game:GetService("RunService")
			local Players = game:GetService("Players")
			return RunService:IsEdit() and game.PlaceId ~= 0 and #Players:GetPlayers() > 0
		end)
		return ok and result == true
	end)()

	self.tree = Tree.new()
	self.client = Client.new(host or Config:get("Host"), port or Config:get("Port"), Config:get("Https"))
	self.processor = Processor.new(self.tree, self.client)
	self.watcher = Watcher.new()
	self.executor = Executor.new()
	self.scriptCache = {} :: { [Instance]: { hash: string, compiledOk: boolean?, compileErr: any?, conns: { RBXScriptConnection } } }

	LogCapture.start()

	self.__prompt = function(_message: string, _changes: Types.Changes?, _tree: any): boolean
		return true
	end
	self.__ready = function(_project: Types.Project) end
	self.__sync = function(_kind: Types.MessageKind, _data: any) end
	self.__syncLog = function(_dir: string, _items: { string }) end
	self.__progress = function(_state: "Synced" | "Syncing" | "Error", _detail: any) end
	self.__switchServer = function(_data: Types.SwitchServer) end

	self:__handleOpenInEditor(Config:get("OpenInEditor"))

	-- Watch for `OpenInEditor setting
	table.insert(
		self.connections,
		Config:onChanged("OpenInEditor", function(enabled)
			self:__handleOpenInEditor(enabled)
		end)
	)

	-- Watch for `TwoWaySync` setting
	table.insert(
		self.connections,
		Config:onChanged("TwoWaySync", function(enabled)
			if enabled then
				self.watcher:start(self.rootInstances)
			else
				self.watcher:stop()
			end
		end)
	)

	return self
end

function Core:run(): Promise.Promise
	return Promise.new(function(_, reject)
		self.status = Core.Status.Connecting

		local initialSyncPriority = Config:get("InitialSyncPriority")

		Log.trace("Fetching server details..")

		local project = self.client:fetchDetails():expect()
		self.project = project
		local isScriptsOnly = project.scriptsOnly == true or Config:get("OnlyCodeMode") == true
		self.processor.read.scriptsOnly = project.scriptsOnly == true
		self.watcher:setScriptsOnly(isScriptsOnly)

		-- Guard against overwriting Studio with stale local scripts on initial connect:
		-- Under default `none` / `studio-first`, NEVER allow automatic disk->Studio push (`Server`).
		-- Under `pull`, pull Studio -> disk (`Client`). Only explicit `push`/`disk-first`
		-- (which requires `--force-initial-push` on the daemon) permits initial disk->Studio push.
		local serverInitialMode = project.initialSyncMode or "none"
		if serverInitialMode == "pull" then
			initialSyncPriority = "Client"
		elseif serverInitialMode == "push" or serverInitialMode == "disk-first" then
			-- Explicitly authorized by `--initial-sync push --force-initial-push`
			if project.requiresInitialPull == true then
				initialSyncPriority = "None"
			end
		else
			if initialSyncPriority == "Server" then
				Log.warn(
					"Initial disk->Studio sync blocked by initial-sync='"
						.. tostring(serverInitialMode)
						.. "' protection (run `polaris pull` / `polaris push` explicitly, or pass `--initial-sync push --force-initial-push`)."
				)
			end
			initialSyncPriority = "None"
		end

		self:__verifyProject(project, true):expect()

		Log.trace("Subscribing to the server queue..")

		self.client:subscribe("edit", self.teamCreate):expect()

		if project.liveOnly == true then
			Log.trace("Connected in live-only Studio bridge mode (no local project sync)")
			self.status = Core.Status.Connected
			self.__ready(project)

			task.spawn(function()
				while self.status == Core.Status.Connected do
					task.wait(5)
					if self.status ~= Core.Status.Connected then
						break
					end
					self.client:sendHeartbeat("edit", false, self.teamCreate):catch(function() end)
				end
			end)

			return self:__startSyncLoop():expect()
		end

		Log.trace("Getting initial snapshot..")

		local snapshot = self.client:getSnapshot():expect()

		Log.trace("Initializing processor..")

		local changes = self.processor:init(snapshot, initialSyncPriority)

		if self.status ~= Core.Status.Connecting then
			return reject(Error.new(Error.Terminated))
		end

		for i, id in project.rootRefs do
			self.rootInstances[i] = self.tree:getInstance(id)
		end

		if initialSyncPriority ~= "None" then
			Log.trace("Processing initial snapshot..")

			if initialSyncPriority == "Server" then
				self:__verifyChanges(changes, true):expect()
				self.processor.write:applyChanges(changes, true)
			elseif changes:total() > 0 then
				local reversed = self.processor:reverseChanges(changes)
				self.client:write(reversed):expect()
			end
		end

		if Config:get("TwoWaySync") then
			self.watcher:start(self.rootInstances)
		end

		self.status = Core.Status.Connected
		self.__ready(project)

		Log.trace("Starting sync loops..")

		-- Periodic heartbeat keeps Playtest / Team Create state fresh on the daemon,
		-- flushes Playtest-queued disk edits when returning to Edit, and detects
		-- dropped subscriptions (HTTP 410) for silent auto-reconnect.
		task.spawn(function()
			local consecutiveFailures = 0
			while self.status == Core.Status.Connected do
				task.wait(4)
				if self.status ~= Core.Status.Connected then
					break
				end
				local ok, err = pcall(function()
					self.client:sendHeartbeat("edit", false, self.teamCreate):expect()
				end)
				if ok then
					consecutiveFailures = 0
				else
					local msg = if type(err) == "table" and err.message then err.message else tostring(err)
					local isGone = string.find(msg, "410", 1, true) ~= nil
						or string.find(msg, "reconnect", 1, true) ~= nil
						or string.find(msg, "NotSubscribed", 1, true) ~= nil
					local isTimeout = string.find(msg, "timed out", 1, true) ~= nil
						or string.find(msg, "Timedout", 1, true) ~= nil

					-- Ignore transient Playtest HTTP timeouts; only reconnect on explicit
					-- 410 Gone (daemon restarted) or 5 consecutive hard transport failures.
					if isGone then
						Log.trace("Heartbeat got 410 Gone, triggering silent reconnect")
						self.silentReconnect = true
						self:stop()
						return
					elseif not isTimeout then
						consecutiveFailures += 1
						if consecutiveFailures >= 5 then
							Log.trace("Heartbeat lost daemon after 5 failures, triggering silent reconnect")
							self.silentReconnect = true
							self:stop()
							return
						end
					end
				end
			end
		end)

		self:__startSyncbackLoop():catch(function(err)
			return reject(err)
		end)

		return self:__startSyncLoop():expect()
	end)
end

function Core:stop()
	Log.trace("Stopping Polaris core..")

	self.status = Core.Status.Disconnecting

	self.watcher:stop()

	if self.client.isSubscribed then
		task.spawn(function()
			-- A prompt that nobody answers would otherwise stay listed after
			-- the plugin is gone
			self:clearConsent()

			self.client:unsubscribe():catch(function(err)
				Log.debug("Failed to unsubscribe from the server", err)
			end)
		end)
	end

	if self.scriptCache then
		for inst, entry in pairs(self.scriptCache) do
			if entry.conns then
				for _, conn in entry.conns do
					pcall(function()
						conn:Disconnect()
					end)
				end
			end
			self.scriptCache[inst] = nil
		end
	end

	Util.clean(self.connections)
end

function Core:onPrompt(callback: (message: string, changes: Types.Changes?, tree: any) -> boolean)
	self.__prompt = function(message, changes)
		if self.status == Core.Status.Disconnecting then
			return false
		end

		return callback(message, changes, self.tree)
	end
end

function Core:onReady(callback: (project: Types.Project) -> ())
	self.__ready = function(project)
		if self.status == Core.Status.Disconnecting then
			return
		end

		return callback(project)
	end
end

function Core:onSync(callback: (kind: Types.MessageKind, data: any) -> ())
	self.__sync = function(kind, data)
		if self.status == Core.Status.Disconnecting then
			return
		end

		return callback(kind, data)
	end
end

function Core:onSyncLog(callback: (dir: string, items: { string }) -> ())
	self.__syncLog = function(dir, items)
		if self.status == Core.Status.Disconnecting then
			return
		end

		return callback(dir, items)
	end
end

-- Reports the state of an in-flight sync operation, so the interface can show
-- what is actually happening instead of assuming everything went fine
function Core:onProgress(callback: (state: "Synced" | "Syncing" | "Error", detail: any) -> ())
	self.__progress = function(state, detail)
		if self.status == Core.Status.Disconnecting then
			return
		end

		return callback(state, detail)
	end
end

function Core:onSwitchServer(callback: (data: Types.SwitchServer) -> ())
	self.__switchServer = function(data)
		if self.status == Core.Status.Disconnecting then
			return
		end

		return callback(data)
	end
end

-- Tells the server which confirmation is on screen, so it stops being
-- invisible outside Studio. Older servers answer 404 and this is a no-op
function Core:announceConsent(kind: string, message: string)
	return self.client:announceConsent(kind, message):catch(function(err)
		Log.trace("Failed to announce the confirmation prompt", err)
	end)
end

function Core:consentDecision(): Promise.TypedPromise<string?>
	return self.client:readConsent()
end

function Core:clearConsent()
	return self.client:clearConsent():catch(function(err)
		Log.trace("Failed to clear the confirmation prompt", err)
	end)
end

function Core.wasExitGraceful(err: Error.Error)
	return err == Error.GameId
		or err == Error.PlaceIds
		or err == Error.TooManyChanges
		or err == Error.MassDeletion
		or err == Error.UnboundProject
		or err == Error.Terminated
end

-- Internal functions

function Core:__verifyProject(project: Types.Project, initial: boolean?): Promise.Promise
	if project.liveOnly == true then
		return Promise.resolve()
	end

	-- A project that declares neither a game nor its places is accepted by any
	-- place. When running in full-tree mode, ask before merging; in safe
	-- `--scripts-only` mode with KeepUnknowns enabled, UI/3D/Audio cannot be
	-- touched so skip the blocking modal.
	if
		initial
		and not project.gameId
		and #project.placeIds == 0
		and not (project.scriptsOnly == true and Config:get("KeepUnknowns"))
	then
		local err = Error.new(Error.UnboundProject, project.name)

		if not self.__prompt(err.message) then
			return Promise.reject(err)
		end
	end

	if not self:__shouldPrompt(initial) then
		return Promise.resolve()
	end

	if project.gameId and project.gameId ~= game.GameId then
		local err = Error.new(Error.GameId, game.GameId, project.gameId)

		if not self.__prompt(err.message) then
			return Promise.reject(err)
		end
	end

	if #project.placeIds > 0 and not table.find(project.placeIds, game.PlaceId) then
		local err = Error.new(Error.PlaceIds, game.PlaceId, project.placeIds)

		if not self.__prompt(err.message) then
			return Promise.reject(err)
		end
	end

	if not SemVer.parse(project.version):isCompatible(SemVer.parse(manifest.package.version)) then
		local err = Error.new(Error.Version, manifest.package.version, project.version)

		return Promise.reject(err)
	end

	return Promise.resolve()
end

function Core:__verifyChanges(changes: Types.Changes, initial: boolean?): Promise.Promise
	local removals = #changes.removals

	-- Deleting instances cannot be undone from the disk, so a mass removal is
	-- always confirmed, even when prompts are turned off
	if removals > Config:get("RemovalsThreshold") then
		local err = Error.new(Error.MassDeletion, removals)

		if not self.__prompt(err.message, changes) then
			return Promise.reject(err)
		end

		return Promise.resolve()
	end

	if not self:__shouldPrompt(initial) then
		return Promise.resolve()
	end

	if Changes.Total(changes) > Config:get("ChangesThreshold") then
		local err = Error.new(Error.TooManyChanges, #changes.additions, #changes.updates, #changes.removals)

		if not self.__prompt(err.message, changes) then
			return Promise.reject(err)
		end
	end

	return Promise.resolve()
end

function Core:__extractChangeNames(changes: Types.Changes): { string }
	local names = {}
	local seen = {}

	local function pushName(label: string?)
		if label and label ~= "" and not seen[label] and #names < 6 then
			seen[label] = true
			table.insert(names, label)
		end
	end

	if changes.additions then
		for _, snap in changes.additions do
			pushName(`+{snap.name}`)
		end
	end
	if changes.updates then
		for _, snap in changes.updates do
			local inst = self.tree:getInstance(snap.id)
			pushName(snap.name or (inst and inst.Name))
		end
	end
	if changes.removals then
		for _, obj in changes.removals do
			local inst = if typeof(obj) == "Instance" then obj else self.tree:getInstance(obj)
			if inst then
				pushName(`-{inst.Name}`)
			end
		end
	end

	return names
end

function Core:__startSyncLoop()
	return Promise.new(function(resolve, reject)
		local lastTick = os.clock()

		while self.status == Core.Status.Connected do
			local message = self.client:read():expect() :: Types.Message?
			local now = os.clock()

			-- Detect wake-up after Playtest pause and notify daemon immediately so
			-- queued Playtest disk writes flush cleanly on return to Edit.
			if now - lastTick > 4 then
				self.client:sendHeartbeat("edit", false, self.teamCreate):catch(function() end)
			end
			lastTick = now

			if not message then
				continue
			end

			local kind = next(message) :: Types.MessageKind
			local data = message[kind] :: any

			Log.trace("Received message:", kind)

			if kind == "SyncChanges" then
				-- On `--live` bridges, Studio skipped initial snapshot hydration; reconcile
				-- the attached project's snapshot on demand before applying explicit push/sync-file edits.
				if self.project and self.project.liveOnly == true then
					local needsHydrate = false
					if data.additions then
						for _, add in data.additions do
							if add.parent and not self.tree:getInstance(add.parent) then
								needsHydrate = true
								break
							end
						end
					end
					if not needsHydrate and data.updates then
						for _, upd in data.updates do
							if upd.id and not self.tree:getInstance(upd.id) then
								needsHydrate = true
								break
							end
						end
					end
					if not needsHydrate and data.removals then
						for _, rem in data.removals do
							if typeof(rem) ~= "Instance" and not self.tree:getInstance(rem) then
								needsHydrate = true
								break
							end
						end
					end
					if needsHydrate then
						local snapOk, snapshot = pcall(function()
							return self.client:getSnapshot():expect()
						end)
						if snapOk and snapshot then
							pcall(function()
								self.processor:reconcile(snapshot)
							end)
						end
					end
				end

				self:__verifyChanges(data):expect()

				self.__progress("Syncing", data)

				local ok, result = pcall(self.processor.write.applyChanges, self.processor.write, data)

				if not ok then
					self.__progress("Error", result)

					return reject(Error.new(Error.ApplyFailed, tostring(result)))
				end

				self.lastSync = os.clock()

				local names = self:__extractChangeNames(data)
				if #names > 0 then
					self.__syncLog("↓", names)
				end

				self.__progress("Synced", data)
				self.__sync(kind, data)
			elseif kind == "SyncDetails" then
				self:__verifyProject(data):expect()

				if not equals(self.project.rootRefs, data.rootRefs) then
					self.rootInstances = {}

					for i, id in data.rootRefs do
						self.rootInstances[i] = self.tree:getInstance(id)
					end

					self.watcher:restart(self.rootInstances)
				end

				self.project = data
				self.processor.read.scriptsOnly = data.scriptsOnly == true
				self.watcher:setScriptsOnly(data.scriptsOnly == true or Config:get("OnlyCodeMode") == true)

				self.__sync(kind, data)
			elseif kind == "ExecuteCode" then
				self.executor:execute(
					data.code,
					data.requestId,
					data.mode or "edit",
					self.client,
					data.rollback,
					data.timeoutMs
				)
			elseif kind == "DiffRequest" then
				self:__handleDiffRequest(data)
			elseif kind == "PullRequest" then
				self:__handlePullRequest(data)
			elseif kind == "PullInstanceRequest" then
				self:__handlePullInstanceRequest(data)
			elseif kind == "PushInstanceRequest" then
				self:__handlePushInstanceRequest(data)
			elseif kind == "SavePlaceRequest" then
				self:__handleSavePlaceRequest(data)
			elseif kind == "InspectFileRequest" then
				self:__handleInspectFileRequest(data)
			elseif kind == "CompileCheckRequest" then
				self:__handleCompileCheckRequest(data)
			elseif kind == "VerifySyncRequest" then
				self:__handleVerifySyncRequest(data)
			elseif kind == "TreeRequest" then
				self:__handleTreeRequest(data)
			elseif kind == "InspectInstanceRequest" then
				self:__handleInspectInstanceRequest(data)
			elseif kind == "GetLogsRequest" then
				self:__handleGetLogsRequest(data)
			elseif kind == "SearchRequest" then
				self:__handleSearchRequest(data)
			elseif kind == "SetPropsRequest" then
				self:__handleSetPropsRequest(data)
			elseif kind == "DiagnoseRequest" then
				self:__handleDiagnoseRequest(data)
			elseif kind == "SmokeProbeRequest" then
				self:__handleSmokeProbeRequest(data)
			elseif kind == "ResolveAssetsRequest" then
				self:__handleResolveAssetsRequest(data)
			elseif kind == "InstallMeshRequest" then
				self:__handleInstallMeshRequest(data)
			elseif kind == "RaycastAuditRequest" then
				self:__handleRaycastAuditRequest(data)
			elseif kind == "AabbOverlapRequest" then
				self:__handleAabbOverlapRequest(data)
			elseif kind == "ApplyLightingRequest" then
				self:__handleApplyLightingRequest(data)
			elseif kind == "TerrainSplineRequest" then
				self:__handleTerrainSplineRequest(data)
			elseif kind == "SyncAckRequest" then
				if data.requestId then
					local ackPayload: { [string]: any } = {
						ok = true,
						acknowledged = true,
					}
					local recentErrors = LogCapture.drainRecentErrors(5)
					if #recentErrors > 0 then
						ackPayload.recentErrors = recentErrors
					end
					self.client:sendRpcResult(data.requestId, ackPayload):catch(function() end)
				end
			elseif kind == "SwitchServer" then
				if matchesTargetPlace(data, self.client.port) then
					self.__switchServer(data)
					return resolve()
				end
			elseif kind == "Disconnect" then
				reject(Error.new(Error.Disconnected, data.message))
			else
				local err = Error.new(Error.UnknownEvent, kind, data)
				Log.warn(err)
			end
		end

		resolve()
	end)
end

function Core:__serializeDiffChanges(changes: Types.Changes, onlyCode: boolean?)
	local Dom = require(Polaris.Lib.Dom)

	local function readStudioSha(inst: Instance?, label: string): string?
		if not inst or not inst:IsA("LuaSourceContainer") then
			return nil
		end
		local readOk, sourceVal = Dom.readProperty(inst, "Source")
		if not readOk or type(sourceVal) ~= "string" then
			return nil
		end
		local cached = self:__getCachedScript(inst, sourceVal, label, false)
		return cached and cached.hash or nil
	end

	local additions = {}
	for _, snap in changes.additions do
		local parent = self.tree:getInstance(snap.parent)
		local path = if parent then `{parent:GetFullName()}.{snap.name}` else snap.name
		table.insert(additions, {
			kind = "add",
			name = snap.name,
			className = snap.class,
			path = path,
			properties = {},
		})
	end

	local updates = {}
	for _, snap in changes.updates do
		local inst = self.tree:getInstance(snap.id)
		local props = {}
		if snap.properties then
			for propName in pairs(snap.properties) do
				table.insert(props, propName)
			end
		end
		local fullPath = if inst then inst:GetFullName() else "?"
		local entry: { [string]: any } = {
			kind = "update",
			name = snap.name or (inst and inst.Name or "?"),
			className = snap.class or (inst and inst.ClassName or "?"),
			path = fullPath,
			properties = props,
		}
		local studioSha = readStudioSha(inst, fullPath)
		if studioSha then
			entry.studioSha = studioSha
		end
		table.insert(updates, entry)
	end

	local removals = {}
	local function pushRemoval(inst: Instance)
		if string.sub(inst.Name, 1, 17) == "__PolarisPlaytest" then
			return
		end
		local fullPath = inst:GetFullName()
		local entry: { [string]: any } = {
			kind = "remove",
			name = inst.Name,
			className = inst.ClassName,
			path = fullPath,
			properties = {},
		}
		local studioSha = readStudioSha(inst, fullPath)
		if studioSha then
			entry.studioSha = studioSha
		end
		table.insert(removals, entry)
	end

	for _, obj in changes.removals do
		local inst = if typeof(obj) == "Instance" then obj else self.tree:getInstance(obj)
		if inst and onlyCode and not inst:IsA("LuaSourceContainer") then
			for _, desc in ipairs(inst:GetDescendants()) do
				if desc:IsA("LuaSourceContainer") then
					pushRemoval(desc)
				end
			end
		elseif inst then
			pushRemoval(inst)
		else
			table.insert(removals, {
				kind = "remove",
				name = "?",
				className = "?",
				path = "?",
				properties = {},
			})
		end
	end

	return additions, updates, removals
end

local function roundVisualNum(v: any): any
	if type(v) == "number" then
		return math.floor(v * 1000 + 0.5) / 1000
	end
	return v
end

local function color3Hex(c: any): string?
	if typeof(c) ~= "Color3" then
		return nil
	end
	return string.format("#%02X%02X%02X", math.clamp(math.floor(c.R * 255 + 0.5), 0, 255), math.clamp(math.floor(c.G * 255 + 0.5), 0, 255), math.clamp(math.floor(c.B * 255 + 0.5), 0, 255))
end

function Core:__collectVisualState(): { [string]: any }
	local Lighting = game:GetService("Lighting")
	local StarterGui = game:GetService("StarterGui")
	local ReplicatedStorage = game:GetService("ReplicatedStorage")

	-- 1. StarterGui ScreenGuis (DisplayOrder, Enabled, insets, etc.)
	local screenGuis = {}
	local orderBuckets: { [number]: { string } } = {}
	for _, child in ipairs(StarterGui:GetChildren()) do
		if child:IsA("ScreenGui") then
			local order = child.DisplayOrder
			local enabled = child.Enabled
			if enabled then
				if not orderBuckets[order] then
					orderBuckets[order] = {}
				end
				table.insert(orderBuckets[order], child.Name)
			end
			table.insert(screenGuis, {
				path = child:GetFullName(),
				name = child.Name,
				displayOrder = order,
				enabled = enabled,
				resetOnSpawn = child.ResetOnSpawn,
				zIndexBehavior = tostring(child.ZIndexBehavior),
				screenInsets = tostring(child.ScreenInsets),
				ignoreGuiInset = child.IgnoreGuiInset,
				childCount = #child:GetChildren(),
			})
		end
	end
	table.sort(screenGuis, function(a, b)
		if a.displayOrder ~= b.displayOrder then
			return a.displayOrder < b.displayOrder
		end
		return a.name < b.name
	end)

	local displayOrderCollisions = {}
	for order, names in pairs(orderBuckets) do
		if #names > 1 then
			table.sort(names)
			table.insert(displayOrderCollisions, {
				displayOrder = order,
				screenGuis = names,
			})
		end
	end
	table.sort(displayOrderCollisions, function(a, b)
		return a.displayOrder < b.displayOrder
	end)

	-- 2. Lighting properties & post-processing/sky children
	local lightingProps: { [string]: any } = {}
	local lightingScalarKeys = {
		"ClockTime",
		"Brightness",
		"ExposureCompensation",
		"GlobalShadows",
		"ShadowSoftness",
		"EnvironmentDiffuseScale",
		"EnvironmentSpecularScale",
		"FogStart",
		"FogEnd",
	}
	for _, k in ipairs(lightingScalarKeys) do
		local okProp, val = pcall(function()
			return (Lighting :: any)[k]
		end)
		if okProp then
			lightingProps[k] = roundVisualNum(val)
		end
	end
	local okTech, techVal = pcall(function()
		return tostring(Lighting.Technology)
	end)
	if okTech then
		lightingProps.Technology = techVal
	end
	for _, ck in ipairs({ "Ambient", "OutdoorAmbient", "FogColor" }) do
		local okCol, colVal = pcall(function()
			return (Lighting :: any)[ck]
		end)
		if okCol then
			local hex = color3Hex(colVal)
			if hex then
				lightingProps[ck] = hex
			end
		end
	end

	local lightingChildren = {}
	for _, child in ipairs(Lighting:GetChildren()) do
		if
			child:IsA("Atmosphere")
			or child:IsA("Sky")
			or child:IsA("PostEffect")
		then
			local entry: { [string]: any } = {
				path = child:GetFullName(),
				name = child.Name,
				className = child.ClassName,
			}
			for _, pk in ipairs({ "Enabled", "Density", "Offset", "Glare", "Haze", "Intensity", "Size", "Threshold", "Brightness", "Contrast", "Saturation" }) do
				local okP, v = pcall(function()
					return (child :: any)[pk]
				end)
				if okP and v ~= nil then
					entry[pk] = roundVisualNum(v)
				end
			end
			table.insert(lightingChildren, entry)
		end
	end
	table.sort(lightingChildren, function(a, b)
		return a.path < b.path
	end)

	-- 3. SurfaceAppearance inventory across Workspace & ReplicatedStorage (capped at 200)
	local surfaceAppearances = {}
	local emptyColorMaps = {}
	local totalSurfaceAppearances = 0
	local MAX_SA = 200
	for _, root in ipairs({ workspace, ReplicatedStorage }) do
		for _, desc in ipairs(root:GetDescendants()) do
			if desc:IsA("SurfaceAppearance") then
				totalSurfaceAppearances += 1
				local fullPath = desc:GetFullName()
				local colorMap = tostring(desc.ColorMap or "")
				if colorMap == "" then
					table.insert(emptyColorMaps, fullPath)
				end
				if #surfaceAppearances < MAX_SA then
					table.insert(surfaceAppearances, {
						path = fullPath,
						colorMap = colorMap,
						normalMap = tostring(desc.NormalMap or ""),
						metalnessMap = tostring(desc.MetalnessMap or ""),
						roughnessMap = tostring(desc.RoughnessMap or ""),
						alphaMode = tostring(desc.AlphaMode),
						color = color3Hex(desc.Color),
					})
				end
			end
		end
	end
	table.sort(surfaceAppearances, function(a, b)
		return a.path < b.path
	end)

	return {
		screenGuis = screenGuis,
		displayOrderCollisions = displayOrderCollisions,
		lighting = lightingProps,
		lightingChildren = lightingChildren,
		surfaceAppearances = surfaceAppearances,
		surfaceAppearanceCount = totalSurfaceAppearances,
		emptyColorMaps = emptyColorMaps,
	}
end

function Core:__handleDiffRequest(data: Types.DiffRequest)
	task.spawn(function()
		local prevScriptsOnly = self.processor.read.scriptsOnly
		if data.scriptsOnly ~= nil then
			self.processor.read.scriptsOnly = data.scriptsOnly
		end

		local ok, err = pcall(function()
			local snapshot = self.client:getSnapshot():expect()
			self.processor:reconcile(snapshot)
			local onlyCode = self.processor.read:isOnlyCode()
			local changes = Changes.new()
			for _, child in snapshot.children do
				changes:join(self.processor:diff(child, snapshot.id, onlyCode))
			end
			local additions, updates, removals = self:__serializeDiffChanges(changes, onlyCode)
			local visualState = nil
			if data.includeVisual ~= false then
				local vOk, vState = pcall(function()
					return self:__collectVisualState()
				end)
				if vOk then
					visualState = vState
				end
			end
			self.client:sendRpcResult(data.requestId, {
				ok = true,
				studioDiffV2 = true,
				additions = additions,
				updates = updates,
				removals = removals,
				visualState = visualState,
			}):expect()
		end)

		self.processor.read.scriptsOnly = prevScriptsOnly

		if not ok then
			self.client:sendRpcResult(data.requestId, {
				ok = false,
				error = tostring(err),
			}):catch(function() end)
		end
	end)
end

function Core:__handlePullRequest(data: Types.PullRequest)
	task.spawn(function()
		local prevScriptsOnly = self.processor.read.scriptsOnly
		if data.scriptsOnly ~= nil then
			self.processor.read.scriptsOnly = data.scriptsOnly
		end

		local ok, err = pcall(function()
			local snapshot = self.client:getSnapshot():expect()
			self.processor:reconcile(snapshot)
			local changes = Changes.new()
			for _, child in snapshot.children do
				changes:join(self.processor:diff(child, snapshot.id, true))
			end
			local isDryRun = data.dryRun == true
			local reversed = self.processor:reverseChanges(changes, isDryRun)
			local additionsCount = #reversed.additions
			local updatesCount = #reversed.updates
			local removalsCount = #reversed.removals

			if not isDryRun and reversed:total() > 0 then
				self.client:write(reversed, true):expect()
			end

			self.client:sendRpcResult(data.requestId, {
				ok = true,
				dryRun = isDryRun,
				additions = additionsCount,
				updates = updatesCount,
				removals = removalsCount,
			}):expect()
		end)

		self.processor.read.scriptsOnly = prevScriptsOnly

		if not ok then
			self.client:sendRpcResult(data.requestId, {
				ok = false,
				error = tostring(err),
			}):catch(function() end)
		end
	end)
end

function Core:__handleInspectFileRequest(data: Types.InspectFileRequest)
	task.spawn(function()
		local Dom = require(Polaris.Lib.Dom)
		local inst = self.tree:getInstance(data.instanceId)
		if not inst and self.project and self.project.liveOnly == true then
			local snapOk, snapshot = pcall(function()
				return self.client:getSnapshot():expect()
			end)
			if snapOk and snapshot then
				pcall(function()
					self.processor:reconcile(snapshot)
				end)
				inst = self.tree:getInstance(data.instanceId)
			end
		end
		if not inst then
			self.client:sendRpcResult(data.requestId, {
				ok = true,
				exists = false,
			}):catch(function() end)
			return
		end

		local source = nil
		if inst:IsA("LuaSourceContainer") then
			local readOk, val = Dom.readProperty(inst, "Source")
			if readOk and type(val) == "string" then
				source = val
			end
		end

		self.client:sendRpcResult(data.requestId, {
			ok = true,
			exists = true,
			name = inst.Name,
			className = inst.ClassName,
			source = source,
		}):catch(function() end)
	end)
end

local function resolveInstancePath(pathStr: string): Instance?
	local cleaned = string.gsub(pathStr, "^game%.", "")
	local current: Instance = game
	for segment in string.gmatch(cleaned, "[^%.%/]+") do
		local nextInst = current:FindFirstChild(segment)
		if not nextInst and current == game then
			local ok, svc = pcall(function()
				return game:GetService(segment)
			end)
			if ok then
				nextInst = svc
			end
		end
		if not nextInst then
			return nil
		end
		current = nextInst
	end
	return if current == game then nil else current
end

function Core:__handlePullInstanceRequest(data: Types.PullInstanceRequest)
	task.spawn(function()
		local target = resolveInstancePath(data.instancePath)
		if not target then
			self.client
				:sendSnapshotResult(data.requestId, false, nil, `Instance not found: {data.instancePath}`)
				:catch(function() end)
			return
		end

		local ReadProcessor = require(script.Processor.Read)
		local TempTree = Tree.new()
		local reader = ReadProcessor.new(TempTree)
		reader.scriptsOnly = false
		-- Temporarily ensure the parent is registered so onAdd builds a complete subtree
		local parentId = require(Polaris.Helpers.generateRef)()
		TempTree:insertInstance(target.Parent or game, parentId, require(script.Meta).new())

		local prevOnlyCode = Config:get("OnlyCodeMode")
		local ok, snapshotOrErr = pcall(function()
			return reader:onAdd(target, parentId)
		end)
		local _ = prevOnlyCode

		if ok and snapshotOrErr then
			snapshotOrErr.parent = parentId
			self.client
				:sendSnapshotResult(data.requestId, true, snapshotOrErr, nil)
				:catch(function(err)
					Log.warn("Failed to send pull-instance snapshot:", err)
				end)
		else
			self.client
				:sendSnapshotResult(data.requestId, false, nil, tostring(snapshotOrErr or "Failed to serialize instance"))
				:catch(function() end)
		end
	end)
end

local function extractMeshUri(properties: { [string]: any }?): string?
	if type(properties) ~= "table" then
		return nil
	end
	local mc = properties.MeshContent
	if type(mc) == "table" then
		local content = mc.Content or mc
		if type(content) == "table" and type(content.Uri) == "string" and content.Uri ~= "" then
			return content.Uri
		elseif type(mc.ContentId) == "string" and mc.ContentId ~= "" then
			return mc.ContentId
		end
	end
	local mid = properties.MeshId
	if type(mid) == "table" then
		if type(mid.ContentId) == "string" and mid.ContentId ~= "" then
			return mid.ContentId
		elseif type(mid.String) == "string" and mid.String ~= "" then
			return mid.String
		end
	end
	return nil
end

function Core:__handlePushInstanceRequest(data: Types.PushInstanceRequest)
	task.spawn(function()
		local parentPath = if type(data.parentPath) == "string" and data.parentPath ~= ""
			then data.parentPath
			else "game.Workspace"
		local parent, lastValid, suggestions = StudioQuery.resolvePathDetailed(parentPath)
		if not parent then
			self.client:sendRpcResult(data.requestId, {
				ok = false,
				errorCode = "PARENT_NOT_FOUND",
				error = `Parent not found: {parentPath}`,
				lastValidPath = lastValid,
				closestChildren = suggestions,
			}):catch(function() end)
			return
		end

		if type(data.snapshot) ~= "table" then
			self.client:sendRpcResult(data.requestId, {
				ok = false,
				error = "Missing snapshot payload in PushInstanceRequest",
			}):catch(function() end)
			return
		end

		local Dom = require(Polaris.Lib.Dom)
		local recording = require(Polaris.Helpers.recording)
		local InsertService = game:GetService("InsertService")

		local idToInstance: { [string]: Instance } = {}
		local pendingRefs: { { inst: Instance, prop: string, refId: string } } = {}
		local warnings: { string } = {}
		local builtCount = 0

		local function addWarning(msg: string)
			if #warnings < 25 then
				table.insert(warnings, msg)
			end
		end

		local function buildNode(snap: any, isRoot: boolean): Instance?
			local className = snap.class
			if type(className) ~= "string" or className == "" then
				addWarning("Skipped node with missing ClassName")
				return nil
			end

			local inst: Instance? = nil
			if className == "MeshPart" then
				local meshUri = extractMeshUri(snap.properties)
				if meshUri and string.find(meshUri, "rbxassetid://", 1, true) then
					local collFid = Enum.CollisionFidelity.Default
					local rendFid = Enum.RenderFidelity.Automatic
					if type(snap.properties) == "table" then
						if snap.properties.CollisionFidelity then
							local pOkC, decOkC, valC = pcall(Dom.EncodedValue.decode, snap.properties.CollisionFidelity)
							if pOkC and decOkC and typeof(valC) == "EnumItem" then
								collFid = valC :: any
							end
						end
						if snap.properties.RenderFidelity then
							local pOkR, decOkR, valR = pcall(Dom.EncodedValue.decode, snap.properties.RenderFidelity)
							if pOkR and decOkR and typeof(valR) == "EnumItem" then
								rendFid = valR :: any
							end
						end
					end
					local okMesh, meshInst = pcall(function()
						return InsertService:CreateMeshPartAsync(meshUri, collFid, rendFid)
					end)
					if okMesh and meshInst then
						inst = meshInst
					else
						addWarning(`CreateMeshPartAsync failed for {meshUri}: {tostring(meshInst)}; fell back to empty MeshPart`)
					end
				end
			end

			if not inst then
				if not Dom.isCreatable(className) then
					addWarning(`Class '{className}' is not creatable via Instance.new`)
					return nil
				end
				local okNew, created = pcall(Instance.new, className)
				if not okNew or not created then
					addWarning(`Failed to create '{className}': {tostring(created)}`)
					return nil
				end
				inst = created
			end

			assert(inst ~= nil)
			local nodeName = if isRoot and type(data.nameOverride) == "string" and data.nameOverride ~= ""
				then data.nameOverride
				else snap.name
			if type(nodeName) == "string" and nodeName ~= "" then
				inst.Name = nodeName
			end

			if type(snap.id) == "string" and snap.id ~= "" then
				idToInstance[snap.id] = inst
			end

			if type(snap.properties) == "table" then
				for prop, encodedVal in snap.properties do
					if type(encodedVal) == "table" and next(encodedVal) == "Ref" then
						local refId = encodedVal.Ref
						if type(refId) == "string" and refId ~= "" then
							table.insert(pendingRefs, { inst = inst, prop = prop, refId = refId })
						end
						continue
					end

					-- Skip read-only MeshId/MeshContent/InitialSize already applied by CreateMeshPartAsync
					if className == "MeshPart" and (prop == "MeshId" or prop == "MeshContent" or prop == "InitialSize") then
						continue
					end

					local pOk, decOk, decVal = pcall(Dom.EncodedValue.decode, encodedVal)
					if not pOk then
						addWarning(`Decode failed for {className}.{prop}: {tostring(decOk)}`)
						continue
					end
					if not decOk then
						addWarning(`Decode unsupported for {className}.{prop}: {tostring(decVal)}`)
						continue
					end

					local writeOk, reason = Dom.writeProperty(inst, prop, decVal)
					if not writeOk then
						-- Fallback direct property write for Studio properties missing from reflection db
						local directOk = pcall(function()
							(inst :: any)[prop] = decVal
						end)
						if not directOk then
							addWarning(`Write failed for {className}.{prop}: {tostring(if type(reason) == "table" then reason.kind else reason)}`)
						end
					end
				end
			end

			builtCount += 1

			if type(snap.children) == "table" then
				for _, childSnap in snap.children do
					local childInst = buildNode(childSnap, false)
					if childInst then
						childInst.Parent = inst
					end
				end
			end

			return inst
		end

		local rootInst: Instance? = nil
		local replaced = false
		local replacedCount = 0

		local recOk, recErr = recording.run("Polaris: Push Instance", function()
			rootInst = buildNode(data.snapshot, true)
			if not rootInst then
				error("Failed to construct root instance from snapshot")
			end

			for _, item in pendingRefs do
				local resolved = idToInstance[item.refId]
				if resolved then
					pcall(function()
						(item.inst :: any)[item.prop] = resolved
					end)
				end
			end

			if data.replace ~= false then
				local targetName = (rootInst :: Instance).Name
				for _, existing in parent:GetChildren() do
					if existing.Name == targetName then
						existing:Destroy()
						replaced = true
						replacedCount += 1
					end
				end
			end

			(rootInst :: Instance).Parent = parent
		end, false)

		if not recOk or not rootInst then
			if rootInst then
				pcall(function()
					(rootInst :: Instance):Destroy()
				end)
			end
			self.client:sendRpcResult(data.requestId, {
				ok = false,
				parent = if parent == game then "game" else parent:GetFullName(),
				error = tostring(recErr or "Failed to insert instance"),
				warnings = if #warnings > 0 then warnings else nil,
			}):catch(function() end)
			return
		end

		self.client:sendRpcResult(data.requestId, {
			ok = true,
			parent = if parent == game then "game" else parent:GetFullName(),
			path = (rootInst :: Instance):GetFullName(),
			name = (rootInst :: Instance).Name,
			className = (rootInst :: Instance).ClassName,
			replaced = replaced,
			replacedCount = replacedCount,
			instanceCount = builtCount,
			warnings = if #warnings > 0 then warnings else nil,
		}):catch(function() end)
	end)
end

function Core:__handleSavePlaceRequest(data: Types.SavePlaceRequest)
	task.spawn(function()
		local draftsCommitted = 0
		pcall(function()
			local DraftsService = game:GetService("DraftsService")
			local drafts = DraftsService:GetDrafts()
			if drafts and #drafts > 0 then
				DraftsService:CommitEditsAsync(drafts)
				draftsCommitted = #drafts
			end
		end)

		local setWaypoint = require(Polaris.Helpers.setWaypoint)
		setWaypoint("Save", data.notes or "Polaris Save")

		local savedNatively = false
		pcall(function()
			(game :: any):SavePlace()
			savedNatively = true
		end)

		self.client
			:sendRpcResult(data.requestId, {
				ok = true,
				status = if savedNatively then "Saved" else "DraftsCommitted",
				method = if savedNatively then "native" else "waypoint",
				needsShortcut = not savedNatively,
				draftsCommitted = draftsCommitted,
				version = game.PlaceVersion,
				notes = data.notes,
			})
			:catch(function() end)
	end)
end

-- Compiles candidate Luau scripts using Roblox Studio's real VM compiler (`loadstring`)
-- before pushing changes so limits like >200 local registers are caught immediately.
function Core:__handleCompileCheckRequest(data: Types.CompileCheckRequest)
	task.spawn(function()
		local compileErrors = {}
		local scripts = data.scripts or {}

		for _, item in scripts do
			local file = item.file or "<script>"
			local source = item.source or ""
			if type(loadstring) == "function" then
				local lsOk, fn, compileErr = pcall(loadstring, source, "@" .. file)
				if lsOk and not fn then
					table.insert(compileErrors, parseCompileError(file, compileErr))
				end
			end
		end

		self.client
			:sendRpcResult(data.requestId, {
				ok = #compileErrors == 0,
				compileErrors = compileErrors,
			})
			:catch(function() end)
	end)
end

function Core:__getCachedScript(inst: Instance, sourceVal: string, file: string, shouldValidate: boolean)
	local cached = self.scriptCache[inst]
	local didHeavyWork = false

	if not cached then
		didHeavyWork = true
		local conns: { RBXScriptConnection } = {}
		local function invalidate()
			local entry = self.scriptCache[inst]
			if entry then
				for _, c in entry.conns do
					pcall(function()
						c:Disconnect()
					end)
				end
				self.scriptCache[inst] = nil
			end
		end
		table.insert(conns, inst:GetPropertyChangedSignal("Source"):Connect(invalidate))
		table.insert(
			conns,
			inst.AncestryChanged:Connect(function(_, parent)
				if parent == nil then
					invalidate()
				end
			end)
		)
		cached = {
			hash = Sha256.source(sourceVal),
			compiledOk = nil,
			compileErr = nil,
			conns = conns,
		}
		self.scriptCache[inst] = cached
	end

	if shouldValidate and cached.compiledOk == nil then
		didHeavyWork = true
		if type(loadstring) == "function" then
			local lsOk, fn, compileErr = pcall(loadstring, sourceVal, "@" .. file)
			if not lsOk then
				cached.compiledOk = true
				cached.compileErr = nil
			elseif fn then
				cached.compiledOk = true
				cached.compileErr = nil
			else
				cached.compiledOk = false
				cached.compileErr = compileErr
			end
		else
			cached.compiledOk = true
			cached.compileErr = nil
		end
	end

	return cached, didHeavyWork
end

local function countDuplicateScriptOrFolderSiblings(inst: Instance): number
	local dupCount = 0
	local parent = inst.Parent
	if parent then
		for _, child in parent:GetChildren() do
			if child ~= inst and child.Name == inst.Name and child:IsA("LuaSourceContainer") then
				dupCount += 1
			end
		end
	end

	local ancestor = parent
	while ancestor and ancestor ~= game and ancestor.Parent and ancestor.Parent ~= game do
		if ancestor.ClassName == "Folder" then
			for _, sibling in ancestor.Parent:GetChildren() do
				if sibling ~= ancestor and sibling.Name == ancestor.Name and sibling.ClassName == "Folder" then
					dupCount += 1
				end
			end
		end
		ancestor = ancestor.Parent
	end

	return dupCount
end

-- Verifies live SHA-256 of synced scripts in Studio against disk hashes (using
-- per-instance Source-invalidated caching + periodic yielding to keep Studio responsive).
function Core:__handleVerifySyncRequest(data: Types.VerifySyncRequest)
	task.spawn(function()
		local Dom = require(Polaris.Lib.Dom)
		local mismatched = {}
		local compileErrors = {}
		local checked = 0
		local heavyOps = 0
		local scripts = data.scripts or {}
		local shouldValidate = data.validate == true

		for _, entry in scripts do
			checked += 1
			local inst = self.tree:getInstance(entry.id)
			if inst and inst ~= game and inst.Parent == nil then
				self.tree:removeById(entry.id)
				inst = nil
			end
			if not inst and entry.path and entry.path ~= "" then
				inst = resolveInstancePath(entry.path)
			end

			if not inst or not inst:IsA("LuaSourceContainer") then
				table.insert(mismatched, {
					file = entry.file,
					path = entry.path,
					reason = "missing_in_studio",
					diskHash = entry.diskHash,
				})
				continue
			end

			local readOk, sourceVal = Dom.readProperty(inst, "Source")
			if not readOk or type(sourceVal) ~= "string" then
				table.insert(mismatched, {
					file = entry.file,
					path = entry.path,
					reason = "unreadable_source",
					diskHash = entry.diskHash,
				})
				continue
			end

			local cached, didHeavy = self:__getCachedScript(inst, sourceVal, entry.file, shouldValidate)
			if didHeavy then
				heavyOps += 1
				if heavyOps % 25 == 0 then
					task.wait()
				end
			end

			local studioHash = cached.hash
			local dupCount = countDuplicateScriptOrFolderSiblings(inst)
			if studioHash ~= entry.diskHash then
				table.insert(mismatched, {
					file = entry.file,
					path = entry.path,
					reason = "hash_mismatch",
					diskHash = entry.diskHash,
					studioHash = studioHash,
				})
			elseif dupCount > 0 then
				table.insert(mismatched, {
					file = entry.file,
					path = entry.path,
					reason = "duplicate_sibling",
					diskHash = entry.diskHash,
					studioHash = studioHash,
					duplicateCount = dupCount,
				})
			end

			if shouldValidate and cached.compiledOk == false then
				table.insert(compileErrors, parseCompileError(entry.file, cached.compileErr))
			end
		end

		local verifyPayload: { [string]: any } = {
			ok = #compileErrors == 0,
			acknowledged = true,
			inSync = #mismatched == 0,
			checkedScripts = checked,
			mismatched = mismatched,
			compileErrors = compileErrors,
		}
		local recentErrors = LogCapture.drainRecentErrors(5)
		if #recentErrors > 0 then
			verifyPayload.recentErrors = recentErrors
		end
		self.client:sendRpcResult(data.requestId, verifyPayload):catch(function() end)
	end)
end

function Core:__handleTreeRequest(data: Types.TreeRequest)
	task.spawn(function()
		local ok, payload = pcall(StudioQuery.buildTree, data)
		if ok then
			self.client:sendRpcResult(data.requestId, payload):catch(function() end)
		else
			self.client:sendRpcResult(data.requestId, { ok = false, error = tostring(payload) }):catch(function() end)
		end
	end)
end

function Core:__handleInspectInstanceRequest(data: Types.InspectInstanceRequest)
	task.spawn(function()
		local ok, payload = pcall(StudioQuery.inspect, data)
		if ok then
			self.client:sendRpcResult(data.requestId, payload):catch(function() end)
		else
			self.client:sendRpcResult(data.requestId, { ok = false, error = tostring(payload) }):catch(function() end)
		end
	end)
end

function Core:__handleGetLogsRequest(data: Types.GetLogsRequest)
	task.spawn(function()
		local ok, payload = pcall(
			LogCapture.query,
			data.level,
			data.limit,
			data.contains,
			data.clear,
			data.sinceTs,
			data.includeHistory
		)
		if ok then
			self.client:sendRpcResult(data.requestId, payload):catch(function() end)
		else
			self.client:sendRpcResult(data.requestId, { ok = false, error = tostring(payload) }):catch(function() end)
		end
	end)
end

function Core:__handleSearchRequest(data: Types.SearchRequest)
	task.spawn(function()
		local ok, payload = pcall(StudioQuery.search, data)
		if ok then
			self.client:sendRpcResult(data.requestId, payload):catch(function() end)
		else
			self.client:sendRpcResult(data.requestId, { ok = false, error = tostring(payload) }):catch(function() end)
		end
	end)
end

function Core:__handleSetPropsRequest(data: Types.SetPropsRequest)
	task.spawn(function()
		local ok, payload = pcall(StudioQuery.setProps, data, true)
		if ok then
			self.client:sendRpcResult(data.requestId, payload):catch(function() end)
		else
			self.client:sendRpcResult(data.requestId, { ok = false, error = tostring(payload) }):catch(function() end)
		end
	end)
end

function Core:__handleDiagnoseRequest(data: Types.DiagnoseRequest)
	task.spawn(function()
		local ok, payload = pcall(StudioQuery.diagnose, data)
		if ok then
			self.client:sendRpcResult(data.requestId, payload):catch(function() end)
		else
			self.client:sendRpcResult(data.requestId, { ok = false, error = tostring(payload) }):catch(function() end)
		end
	end)
end

function Core:__handleSmokeProbeRequest(data: Types.SmokeProbeRequest)
	task.spawn(function()
		local ok, payload = pcall(StudioQuery.smokeProbe, data)
		if ok then
			self.client:sendRpcResult(data.requestId, payload):catch(function() end)
		else
			self.client:sendRpcResult(data.requestId, { ok = false, error = tostring(payload) }):catch(function() end)
		end
	end)
end

function Core:__handleResolveAssetsRequest(data: Types.ResolveAssetsRequest)
	task.spawn(function()
		local ok, payload = pcall(StudioQuery.resolveAssets, data, true)
		if ok then
			self.client:sendRpcResult(data.requestId, payload):catch(function() end)
		else
			self.client:sendRpcResult(data.requestId, { ok = false, error = tostring(payload) }):catch(function() end)
		end
	end)
end

function Core:__handleInstallMeshRequest(data: Types.InstallMeshRequest)
	task.spawn(function()
		local ok, payload = pcall(StudioQuery.installMesh, data, true)
		if ok then
			self.client:sendRpcResult(data.requestId, payload):catch(function() end)
		else
			self.client:sendRpcResult(data.requestId, { ok = false, error = tostring(payload) }):catch(function() end)
		end
	end)
end

function Core:__handleRaycastAuditRequest(data: Types.RaycastAuditRequest)
	task.spawn(function()
		local ok, payload = pcall(StudioQuery.raycastAudit, data)
		if ok then
			self.client:sendRpcResult(data.requestId, payload):catch(function() end)
		else
			self.client:sendRpcResult(data.requestId, { ok = false, error = tostring(payload) }):catch(function() end)
		end
	end)
end

function Core:__handleAabbOverlapRequest(data: Types.AabbOverlapRequest)
	task.spawn(function()
		local ok, payload = pcall(StudioQuery.aabbOverlap, data)
		if ok then
			self.client:sendRpcResult(data.requestId, payload):catch(function() end)
		else
			self.client:sendRpcResult(data.requestId, { ok = false, error = tostring(payload) }):catch(function() end)
		end
	end)
end

function Core:__handleApplyLightingRequest(data: Types.ApplyLightingRequest)
	task.spawn(function()
		local ok, payload = pcall(StudioQuery.applyLighting, data, true)
		if ok then
			self.client:sendRpcResult(data.requestId, payload):catch(function() end)
		else
			self.client:sendRpcResult(data.requestId, { ok = false, error = tostring(payload) }):catch(function() end)
		end
	end)
end

function Core:__handleTerrainSplineRequest(data: Types.TerrainSplineRequest)
	task.spawn(function()
		local ok, payload = pcall(StudioQuery.terrainSpline, data, true)
		if ok then
			self.client:sendRpcResult(data.requestId, payload):catch(function() end)
		else
			self.client:sendRpcResult(data.requestId, { ok = false, error = tostring(payload) }):catch(function() end)
		end
	end)
end

function Core:__startSyncbackLoop()
	local aggregateChanges = Changes.new()

	return Promise.new(function(resolve)
		task.spawn(function()
			while self.status == Core.Status.Connected do
				task.wait(SYNCBACK_RATE)

				if aggregateChanges:isEmpty() then
					continue
				end

				local changes = aggregateChanges
				aggregateChanges = Changes.new()

				-- Removing something in Studio deletes its files from the disk.
				-- The count is instances, not files: deleting one folder takes
				-- every file under it, so any removal is confirmed here
				if #changes.removals > 0 then
					local err = Error.new(Error.MassSyncback)

					if not self.__prompt(err.message) then
						Log.warn("Discarded a sync back with", #changes.removals, "removals")

						continue
					end
				end

				self.__progress("Syncing", changes)

				self.client
					:write(changes)
					:andThen(function()
						self.__progress("Synced", changes)
					end)
					:catch(function(err)
						self.__progress("Error", err)

						Log.warn("Failed to write changes to the server:", err)
					end)

				local names = self:__extractChangeNames(changes)
				if #names > 0 then
					self.__syncLog("↑", names)
				end

				self.__sync("SyncbackChanges", changes)
			end
		end)

		while self.status == Core.Status.Connected do
			local event = self.watcher:listen() :: Types.WatcherEvent

			if os.clock() - self.lastSync <= SYNCBACK_DEBOUNCE then
				continue
			end

			local kind = event.kind
			local changes = Changes.new()

			Log.trace("Received event:", kind)

			if kind == "Add" then
				local snapshot = self.processor.read:onAdd(event.instance)

				if snapshot then
					changes:add(snapshot)
				end
			elseif kind == "Change" then
				local snapshot = self.processor.read:onChange(event.instance, event.property)

				if snapshot then
					changes:update(snapshot)
				end
			elseif kind == "Remove" then
				local id = self.processor.read:onRemove(event.instance)

				if id then
					changes:remove(id)
				end
			end

			aggregateChanges:join(changes, true)
		end

		resolve()
	end)
end

function Core:__handleOpenInEditor(enabled: boolean)
	if not enabled then
		local connection = self.connections["openInEditor"]

		if connection then
			connection:Disconnect()
			self.connections["openInEditor"] = nil
		end

		return
	end

	self.connections["openInEditor"] = ScriptEditorService.TextDocumentDidOpen:Connect(function(document)
		if self.status ~= Core.Status.Connected then
			return
		end

		if document:IsCommandBar() then
			Log.trace("Document is a command bar, ignoring")
			return
		end

		local id = self.tree:getId(document:GetScript())

		if not id then
			Log.trace("Document is not synced by Polaris, ignoring")
			return
		end

		local line = document:GetSelectionStart()

		self.client
			:open(id, line)
			:andThen(function()
				document:CloseAsync()
			end)
			:catch(function(err)
				Log.debug("Failed to open document in editor:", err)
			end)
	end)
end

function Core:__cleanConnection(id: string)
	local connection = self.connections[id]

	if connection then
		connection:Disconnect()
		self.connections[id] = nil
	end
end

function Core:__shouldPrompt(initial: boolean?): boolean
	local mode = Config:get("DisplayPrompts")

	if mode == "Always" then
		return true
	elseif mode == "Initial" and initial then
		return true
	else
		return false
	end
end

return Core
