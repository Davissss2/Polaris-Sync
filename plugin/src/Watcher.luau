--!strict
local CollectionService = game:GetService("CollectionService")
local ScriptEditorService = game:GetService("ScriptEditorService")

local Polaris = script:FindFirstAncestor("Polaris")

local Signal = require(Polaris.Packages.Signal)

local Types = require(Polaris.Types)
local Log = require(Polaris.Log)

type Watcher = typeof(setmetatable(
	{} :: {
		isActive: boolean,
		scriptsOnly: boolean,
		connections: { [Instance]: { RBXScriptConnection } },
		rootConnections: { RBXScriptConnection },
		tagConnections: { [string | CollectionService]: { RBXScriptConnection } },
		editorConnection: RBXScriptConnection?,
		signal: Signal.Signal,
	},
	{} :: WatcherImpl
))

type WatcherImpl = {
	__index: WatcherImpl,
	new: () -> Watcher,
	setScriptsOnly: (self: Watcher, enabled: boolean) -> (),
	start: (self: Watcher, rootInstances: { Instance }) -> (),
	stop: (self: Watcher) -> (),
	listen: (self: Watcher) -> Types.WatcherEvent,
	restart: (self: Watcher, instances: { Instance }) -> (),
	__connectEvents: (self: Watcher, instance: Instance) -> (),
	__watchTag: (self: Watcher, tag: string) -> (),
	__unwatchTag: (self: Watcher, tag: string) -> (),
	__onAdded: (self: Watcher, instance: Instance) -> (),
	__onChanged: (self: Watcher, instance: Instance, property: string) -> (),
	__onRemoved: (self: Watcher, instance: Instance) -> (),
}

local IGNORED_PROPERTIES: { [string]: boolean } = {
	Parent = true,
	ClassName = true,
	AssemblyLinearVelocity = true,
	AssemblyAngularVelocity = true,
	AssemblyCenterOfMass = true,
	AssemblyMass = true,
	AssemblyRootPart = true,
	Velocity = true,
	RotVelocity = true,
	ResizeIncrement = true,
}

local Watcher: WatcherImpl = {} :: WatcherImpl
Watcher.__index = Watcher

function Watcher.new()
	return setmetatable({
		isActive = false,
		scriptsOnly = false,
		connections = {},
		rootConnections = {},
		tagConnections = {},
		editorConnection = nil,
		signal = Signal.new(),
	}, Watcher)
end

function Watcher:setScriptsOnly(enabled: boolean)
	self.scriptsOnly = enabled == true
end

function Watcher:start(rootInstances)
	Log.trace("Starting watcher.. (scriptsOnly =", self.scriptsOnly, ")")

	self.isActive = true

	for _, root in rootInstances do
		self:__connectEvents(root)

		table.insert(
			self.rootConnections,
			root.DescendantAdded:Connect(function(descendant)
				self:__onAdded(descendant)
			end)
		)
		table.insert(
			self.rootConnections,
			root.DescendantRemoving:Connect(function(descendant)
				self:__onRemoved(descendant)
			end)
		)

		local scanned = 0
		for _, desc in root:GetDescendants() do
			scanned += 1
			if scanned % 1500 == 0 then
				task.wait()
			end
			self:__connectEvents(desc)
		end
	end

	-- In Team Create, editing a script updates the ScriptEditorService draft
	-- before committing to instance.Source. Listening to TextDocumentDidChange
	-- guarantees disk syncback sees Team Create draft edits immediately.
	pcall(function()
		self.editorConnection = ScriptEditorService.TextDocumentDidChange:Connect(function(document)
			if not self.isActive then
				return
			end
			if document:IsCommandBar() then
				return
			end
			local targetScript = document:GetScript()
			if targetScript then
				self:__onChanged(targetScript, "Source")
			end
		end)
	end)

	if not self.scriptsOnly then
		local tagConnections = {}

		table.insert(
			tagConnections,
			CollectionService.TagAdded:Connect(function(tag)
				self:__watchTag(tag)

				for _, instance in CollectionService:GetTagged(tag) do
					self:__onChanged(instance, "Tags")
				end
			end)
		)

		table.insert(
			tagConnections,
			CollectionService.TagRemoved:Connect(function(tag)
				self:__unwatchTag(tag)
			end)
		)

		self.tagConnections[CollectionService] = tagConnections
	end
end

function Watcher:stop()
	Log.trace("Stopping watcher..")

	if self.editorConnection then
		self.editorConnection:Disconnect()
		self.editorConnection = nil
	end

	for _, conn in self.rootConnections do
		conn:Disconnect()
	end

	for _, connections in self.connections do
		for _, connection in connections do
			connection:Disconnect()
		end
	end

	for _, tagConnections in self.tagConnections do
		for _, tagConnection in tagConnections do
			tagConnection:Disconnect()
		end
	end

	self.isActive = false
	self.rootConnections = {}
	self.connections = {}
	self.tagConnections = {}
end

function Watcher:restart(instances)
	if not self.isActive then
		return
	end

	Log.trace("Restarting watcher..")

	self:stop()
	self:start(instances)
end

function Watcher:listen()
	return self.signal:Wait()
end

function Watcher:__connectEvents(instance)
	if instance == workspace.CurrentCamera or self.connections[instance] then
		return
	end

	if self.scriptsOnly then
		if not instance:IsA("LuaSourceContainer") and not instance:IsA("Folder") and not instance:IsA("Configuration") then
			return
		end
	end

	local connections = {}
	local isValue = instance:IsA("ValueBase")

	table.insert(
		connections,
		instance.Changed:Connect(function(property)
			if not IGNORED_PROPERTIES[property] then
				self:__onChanged(instance, isValue and "Value" or property)
			end
		end)
	)

	if not self.scriptsOnly then
		table.insert(
			connections,
			instance.AttributeChanged:Connect(function(_attribute)
				self:__onChanged(instance, "Attributes")
			end)
		)

		for _, tag in instance:GetTags() do
			self:__watchTag(tag)
		end
	end

	self.connections[instance] = connections
end

function Watcher:__watchTag(tag)
	if self.tagConnections[tag] then
		return
	end

	local tagConnections = {}

	table.insert(
		tagConnections,
		CollectionService:GetInstanceAddedSignal(tag):Connect(function(instance)
			self:__onChanged(instance, "Tags")
		end)
	)

	table.insert(
		tagConnections,
		CollectionService:GetInstanceRemovedSignal(tag):Connect(function(instance)
			self:__onChanged(instance, "Tags")
		end)
	)

	self.tagConnections[tag] = tagConnections
end

function Watcher:__unwatchTag(tag)
	local tagConnections = self.tagConnections[tag]

	if tagConnections then
		for _, tagConnection in tagConnections do
			tagConnection:Disconnect()
		end

		self.tagConnections[tag] = nil
	end
end

function Watcher:__onAdded(instance)
	if self.scriptsOnly and not instance:IsA("LuaSourceContainer") and not instance:IsA("Folder") then
		return
	end

	self:__connectEvents(instance)

	self.signal:Fire({
		kind = "Add",
		instance = instance,
	})
end

function Watcher:__onChanged(instance, property)
	self.signal:Fire({
		kind = "Change",
		instance = instance,
		property = property,
	})
end

function Watcher:__onRemoved(instance)
	local connections = self.connections[instance]

	if connections then
		for _, connection in connections do
			connection:Disconnect()
		end

		self.connections[instance] = nil
	end

	if self.scriptsOnly and not instance:IsA("LuaSourceContainer") and not instance:IsA("Folder") then
		return
	end

	self.signal:Fire({
		kind = "Remove",
		instance = instance,
	})
end

return Watcher
