local Polaris = script:FindFirstAncestor("Polaris")

local Dom = require(Polaris.Lib.Dom)

local Log = require(Polaris.Log)
local Util = require(Polaris.Util)
local Types = require(Polaris.Types)
local Config = require(Polaris.Config)
local equals = require(Polaris.Helpers.equals)

local Error = require(script.Parent.Error)
local Changes = require(script.Parent.Changes)

local ReadProcessor = require(script.Read)
local WriteProcessor = require(script.Write)

local function isPackageDescendant(instance: Instance): boolean
	repeat
		if instance:FindFirstChildWhichIsA("PackageLink") then
			return true
		end

		instance = instance.Parent or game
	until instance == game

	return false
end

local function isScriptRelated(instance: Instance): boolean
	return instance:IsA("LuaSourceContainer") or instance:FindFirstChildWhichIsA("LuaSourceContainer", true) ~= nil
end

local Processor = {}
Processor.__index = Processor

function Processor.new(tree, client)
	local self = {
		tree = tree,
		read = ReadProcessor.new(tree),
		write = WriteProcessor.new(tree, client),
	}

	return setmetatable(self, Processor)
end

function Processor:init(snapshot: Types.Snapshot, initialSyncPriority: string): Types.Changes
	Log.trace("Hydrating initial snapshot..")

	self:hydrate(snapshot, game)

	if initialSyncPriority == "None" then
		return Changes.new()
	end

	Log.trace("Diffing initial snapshot..")

	local changes = Changes.new()

	for _, child in snapshot.children do
		changes:join(self:diff(child, snapshot.id, initialSyncPriority == "Client"))
	end

	if initialSyncPriority == "Server" and not Config:get("OverridePackages") then
		local temp = {}

		for _, snapshot in changes.additions do
			local instance = self.tree:getInstance(snapshot.parent)

			if instance and isPackageDescendant(instance) then
				table.insert(temp, snapshot)
			end
		end

		for i, snapshot in temp do
			table.remove(changes.additions, table.find(changes.additions, snapshot))
			temp[i] = nil
		end

		for _, snapshot in changes.updates do
			local instance = self.tree:getInstance(snapshot.id)

			if instance and isPackageDescendant(instance) then
				table.insert(temp, snapshot)
			end
		end

		for i, snapshot in temp do
			table.remove(changes.updates, table.find(changes.updates, snapshot))
			temp[i] = nil
		end

		for _, instance in changes.removals do
			if isPackageDescendant(instance) then
				table.insert(temp, instance)
			end
		end

		for i, instance in temp do
			table.remove(changes.removals, table.find(changes.removals, instance))
			temp[i] = nil
		end
	end

	return changes
end

function Processor:hydrate(snapshot: Types.Snapshot, instance: Instance)
	self.tree:insertInstance(instance, snapshot.id, snapshot.meta)

	local children = instance:GetChildren()
	local hydrated = table.create(#children, false)

	for _, snapshotChild in snapshot.children do
		for index, child in children do
			if hydrated[index] then
				continue
			end

			if child.Name == snapshotChild.name and child.ClassName == snapshotChild.class then
				self:hydrate(snapshotChild, child)
				hydrated[index] = true
				break
			end
		end
	end
end

function Processor:reconcile(snapshot: Types.Snapshot?)
	if not snapshot then
		return
	end

	local validIds: { [string]: boolean } = {}

	local function collectIds(node: Types.Snapshot)
		validIds[buffer.tostring(node.id)] = true

		for _, child in node.children do
			collectIds(child)
		end
	end

	collectIds(snapshot)

	local staleIds = {}
	for strId, inst in pairs(self.tree.instanceMap) do
		if not validIds[strId] or (inst ~= game and inst.Parent == nil) then
			table.insert(staleIds, strId)
		end
	end

	for _, strId in staleIds do
		self.tree:removeById(buffer.fromstring(strId))
	end

	local function hydrateMissing(node: Types.Snapshot, instance: Instance)
		local mapped = self.tree:getInstance(node.id)
		if not mapped then
			if self.tree:getId(instance) then
				return
			end

			self.tree:insertInstance(instance, node.id, node.meta)
			mapped = instance
		end

		local children = mapped:GetChildren()
		local claimed = table.create(#children, false)

		for _, snapshotChild in node.children do
			local existing = self.tree:getInstance(snapshotChild.id)
			if existing and existing.Parent == mapped then
				local index = table.find(children, existing)
				if index then
					claimed[index] = true
				end
				hydrateMissing(snapshotChild, existing)
			end
		end

		for _, snapshotChild in node.children do
			if self.tree:getInstance(snapshotChild.id) then
				continue
			end

			for index, child in children do
				if claimed[index] or self.tree:getId(child) then
					continue
				end

				if child.Name == snapshotChild.name and child.ClassName == snapshotChild.class then
					claimed[index] = true
					hydrateMissing(snapshotChild, child)
					break
				end
			end
		end
	end

	hydrateMissing(snapshot, game)
end

function Processor:diff(snapshot: Types.Snapshot?, parent: Types.Ref, clientPriority: boolean): Types.Changes
	local changes = Changes.new()

	if not snapshot then
		return changes
	end

	local instance = self.tree:getInstance(snapshot.id)

	-- Check if snapshot is new
	if not instance then
		changes:add(snapshot, parent)
		return changes
	end

	-- Diff properties, find updated ones
	-- In scripts-only mode, never mutate or reset properties on non-script
	-- instances (Lighting, Workspace, UI, MeshParts, Audio, etc.)
	local onlyCode = self.read:isOnlyCode()
	local canDiffProps = if onlyCode
		then instance:IsA("LuaSourceContainer")
		else (not clientPriority or ReadProcessor.shouldSyncProperties(instance))

	if canDiffProps then
		local updatedProperties = {}

		for property, default in Dom.getDefaultProperties(instance.ClassName) do
			local value = snapshot.properties[property]

			if value then
				local readSuccess, instanceValue = Dom.readProperty(instance, property)

				if not readSuccess then
					local err = Error.new(Error.ReadFailed, property, instance, instanceValue.kind)
					Log.warn(err)

					continue
				end

				local decodeSuccess, snapshotValue = Dom.EncodedValue.decode(value)

				if not decodeSuccess then
					local err = Error.new(Error.DecodeFailed, property, value)
					Log.warn(err)

					continue
				end

				if not equals(instanceValue, snapshotValue) then
					updatedProperties[property] = value
				end

				-- If snapshot does not have the property we want it to be default
			else
				local readSuccess, instanceValue = Dom.readProperty(instance, property)

				if not readSuccess then
					local err = Error.new(Error.ReadFailed, property, instance, instanceValue.kind)
					Log.warn(err)

					continue
				end

				local _, defaultValue = Dom.EncodedValue.decode(default)

				if not equals(instanceValue, defaultValue) then
					updatedProperties[property] = default
				end
			end
		end

		if next(updatedProperties) then
			changes:update({
				id = snapshot.id,
				properties = updatedProperties,
				meta = snapshot.meta.meshSource and snapshot.meta or nil,
			})
		end
	end

	-- Diff snapshot children, find new ones
	for _, child in snapshot.children do
		local childInstance = self.tree:getInstance(child.id)

		if not childInstance then
			changes:add(child, snapshot.id)
		end
	end

	-- Diff instance children, find removed ones
	local managedScriptNames: { [string]: boolean } = {}
	for _, snapChild in snapshot.children do
		if
			snapChild.class == "Script"
			or snapChild.class == "LocalScript"
			or snapChild.class == "ModuleScript"
		then
			managedScriptNames[snapChild.name] = true
		end
	end

	for _, child in instance:GetChildren() do
		local childId = self.tree:getId(child)
		local childSnapshot = if childId
			then Util.find(snapshot.children, function(snapChild)
				return equals(snapChild.id, childId)
			end)
			else nil

		local isDuplicateManagedScript = not clientPriority
			and child:IsA("LuaSourceContainer")
			and managedScriptNames[child.Name] == true

		if childSnapshot then
			changes:join(self:diff(childSnapshot, snapshot.id, clientPriority))
		elseif
			isDuplicateManagedScript
			or (
				(clientPriority or not ((snapshot.meta and snapshot.meta.keepUnknowns) or Config:get("KeepUnknowns")))
				and (not onlyCode or isScriptRelated(child))
				and Dom.isCreatable(child.ClassName)
			)
		then
			changes:remove(child)
		end
	end

	return changes
end

function Processor:reverseChanges(changes: Types.Changes, dryRun: boolean?): Types.Changes
	Log.trace("Reversing changes..")

	local reversed = Changes.new()

	for _, snapshot in changes.additions do
		reversed:remove(snapshot.id)
	end

	for _, snapshot in changes.updates do
		local instance = self.tree:getInstance(snapshot.id)
		local updated = if instance then self.read:onChange(instance) else nil

		if updated then
			reversed:update(updated)
		end
	end

	for _, instance in changes.removals do
		local snapshot = self.read:onAdd(instance, nil, dryRun)

		if snapshot then
			reversed:add(snapshot)
		end
	end

	return reversed
end

return Processor
