local Polaris = script:FindFirstAncestor("Polaris")

local Dom = require(Polaris.Lib.Dom)

local Log = require(Polaris.Log)
local Types = require(Polaris.Types)
local Config = require(Polaris.Config)

local equals = require(Polaris.Helpers.equals)
local recording = require(Polaris.Helpers.recording)

local Error = require(script.Parent.Parent.Error)

local MESH_RELOAD_PROPERTIES = { "MeshContent", "InitialSize" }

local function loadMesh(path: string): MeshPart?
	local success, mesh = pcall(function()
		-- These templates ship with the upstream installer as `rbxasset://argon/*`.
		-- Vendor equivalent assets and update this path when Polaris ships its own
		return game:GetObjects("rbxasset://argon/" .. path)[1]
	end)

	if not success then
		local err = Error.new(Error.MeshLoadFailed, mesh)
		Log.warn(err)

		return nil
	end

	return mesh
end

local function shouldReloadMesh(mesh: MeshPart, properties: Types.Properties?): boolean
	if not properties then
		return false
	end

	for _, property in MESH_RELOAD_PROPERTIES do
		local value = properties[property]

		if not value then
			continue
		end

		local decodeSuccess, snapshotValue = Dom.EncodedValue.decode(value)

		if not decodeSuccess then
			local err = Error.new(Error.DecodeFailed, property, value)
			Log.warn(err)

			continue
		end

		property = property == "InitialSize" and "MeshSize" or property

		if not equals(mesh[property], snapshotValue) then
			return true
		end
	end

	return false
end

local function isScriptClass(className: string): boolean
	return className == "Script" or className == "LocalScript" or className == "ModuleScript"
end

local function isFolderOrScriptClass(className: string): boolean
	return isScriptClass(className) or className == "Folder"
end

local function isAliveInstance(inst: Instance?): boolean
	return inst ~= nil and (inst == game or inst.Parent ~= nil)
end

local function collectSnapshotIds(snapshot: any, target: { [string]: boolean })
	if snapshot.id then
		target[buffer.tostring(snapshot.id)] = true
	end

	if snapshot.children then
		for _, child in snapshot.children do
			collectSnapshotIds(child, target)
		end
	end
end

local function warnNotCreatable(class: string)
	local err = Error.new(Error.NotCreatable, class)

	if class == "PackageLink" and not Config:get("OverridePackages") then
		Log.info(err)
	else
		Log.warn(err)
	end
end

local WriteProcessor = {}
WriteProcessor.__index = WriteProcessor

function WriteProcessor.new(tree, client)
	return setmetatable({
		tree = tree,
		client = client,
	}, WriteProcessor)
end

function WriteProcessor:findExistingChild(parent: Instance, snapshot: Types.AddedSnapshot): Instance?
	local existingById = self.tree:getInstance(snapshot.id)
	if existingById and not isAliveInstance(existingById) then
		self.tree:removeById(snapshot.id)
		existingById = nil
	end

	if existingById and existingById.Parent == parent and existingById.ClassName == snapshot.class then
		return existingById
	end

	local trackedFallback: Instance? = nil
	for _, child in parent:GetChildren() do
		if child.Name == snapshot.name and child.ClassName == snapshot.class then
			if not self.tree:getId(child) then
				return child
			elseif isFolderOrScriptClass(snapshot.class) and not trackedFallback then
				trackedFallback = child
			end
		end
	end

	return trackedFallback
end

function WriteProcessor:deduplicateSiblings(parent: Instance, keep: Instance, name: string, className: string)
	if not isFolderOrScriptClass(className) then
		return
	end

	if isScriptClass(className) then
		for _, sibling in parent:GetChildren() do
			if sibling ~= keep and sibling.Name == name and sibling:IsA("LuaSourceContainer") then
				Log.warn("Removing duplicate sibling script:", sibling:GetFullName())
				self.tree:removeByInstance(sibling)
				sibling.Parent = nil
			end
		end
	elseif className == "Folder" then
		for _, sibling in parent:GetChildren() do
			if sibling ~= keep and sibling.Name == name and sibling.ClassName == "Folder" then
				for _, nested in sibling:GetChildren() do
					if not nested:IsA("LuaSourceContainer") and keep:FindFirstChild(nested.Name) == nil then
						nested.Parent = keep
					end
				end

				Log.warn("Removing duplicate sibling folder:", sibling:GetFullName())
				self.tree:removeByInstance(sibling)
				sibling.Parent = nil
			end
		end
	end
end

function WriteProcessor:deduplicateAncestorFolders(startFolder: Instance?)
	local folder = startFolder
	while folder and folder ~= game and folder.Parent and folder.Parent ~= game do
		if folder.ClassName == "Folder" then
			self:deduplicateSiblings(folder.Parent, folder, folder.Name, "Folder")
		end
		folder = folder.Parent
	end
end

function WriteProcessor:applyChanges(changes: Types.Changes, initial: boolean?)
	Log.trace("Applying changes..")

	local addedIds: { [string]: boolean } = {}
	for _, snapshot in changes.additions do
		collectSnapshotIds(snapshot, addedIds)
	end

	local preRemovals = {}
	local postRemovals = {}
	for _, object in changes.removals do
		if typeof(object) ~= "Instance" and addedIds[buffer.tostring(object)] then
			table.insert(postRemovals, object)
		else
			table.insert(preRemovals, object)
		end
	end

	local label = if initial then "Polaris: Initial Sync" else "Polaris: Sync"
	local ok, err = recording.run(label, function()
		for _, object in preRemovals do
			self:applyRemoval(object, initial)
		end

		for _, snapshot in changes.additions do
			self:applyAddition(snapshot, initial)
		end

		for _, snapshot in changes.updates do
			self:applyUpdate(snapshot, initial)
		end

		for _, object in postRemovals do
			self:applyRemoval(object, initial)
		end
	end, false)

	if not ok then
		error(err)
	end
end

function WriteProcessor:applyAddition(
	snapshot: Types.AddedSnapshot,
	initial: boolean?,
	skipExisting: boolean?
): Instance?
	Log.trace("Applying addition of", snapshot)

	local parent = self.tree:getInstance(snapshot.parent)
	if parent and not isAliveInstance(parent) then
		self.tree:removeById(snapshot.parent)
		parent = nil
	end

	if not parent then
		if Config:get("LiveHydrate") then
			local addedSnapshot = self.client:getSnapshot(snapshot.parent):expect()

			if addedSnapshot then
				parent = self:applyAddition(addedSnapshot, initial)
				skipExisting = true

				Log.info("Live hydrated parent:", parent)
			end
		end

		if not parent then
			local err = Error.new(Error.NoInstanceAdd, snapshot)
			Log.warn(err)

			return
		end
	end

	if skipExisting then
		local alreadyHydrated = self.tree:getInstance(snapshot.id)
		if
			isAliveInstance(alreadyHydrated)
			and alreadyHydrated.Parent == parent
			and alreadyHydrated.ClassName == snapshot.class
		then
			return alreadyHydrated
		end
	end

	local instance = self:findExistingChild(parent, snapshot)
	local isService = false

	if instance then
		if parent == game and not Dom.isCreatable(snapshot.class) then
			isService = true
		elseif
			snapshot.meta
			and snapshot.meta.meshSource
			and instance:IsA("MeshPart")
			and shouldReloadMesh(instance, snapshot.properties)
		then
			if not self.tree:getId(instance) then
				instance.Parent = nil
			end
			instance = nil
		else
			local prevId = self.tree:getId(instance)
			if prevId and not equals(prevId, snapshot.id) then
				self.tree:removeByInstance(instance)
			end
		end
	end

	if not instance then
		if Dom.isCreatable(snapshot.class) then
			instance = Instance.new(snapshot.class)

			if snapshot.meta.meshSource then
				instance = loadMesh(snapshot.meta.meshSource)

				if not instance then
					return
				end
			end
		elseif parent == game then
			local service = game:FindFirstChildOfClass(snapshot.class)

			if service then
				instance = service
				isService = true
			else
				local err = Error.new(Error.HydrationFailed, snapshot)
				Log.warn(err)

				return
			end
		else
			warnNotCreatable(snapshot.class)
			return
		end
	end

	-- Remove duplicate sibling scripts/folders before writing script source/properties
	if not isService then
		self:deduplicateSiblings(parent, instance, snapshot.name, snapshot.class)
		if isScriptClass(snapshot.class) then
			self:deduplicateAncestorFolders(parent)
		end
	end

	instance.Name = snapshot.name

	for property, value in snapshot.properties do
		local decodeSuccess, decodedValue = Dom.EncodedValue.decode(value)

		if not decodeSuccess then
			local err = Error.new(Error.DecodeFailed, property, value)
			Log.warn(err)

			continue
		end

		local writeSuccess, reason = Dom.writeProperty(instance, property, decodedValue)

		if not writeSuccess then
			local err = Error.new(Error.WriteFailed, property, instance, reason.kind)
			Log.warn(err)
		end
	end

	if not isService and instance.Parent ~= parent then
		instance.Parent = parent
	end

	self.tree:insertInstance(instance, snapshot.id, snapshot.meta)

	for _, child in snapshot.children do
		child.parent = snapshot.id
		self:applyAddition(child, initial)
	end

	return instance
end

function WriteProcessor:applyUpdate(snapshot: Types.UpdatedSnapshot, initial: boolean?): Instance?
	Log.trace("Applying update of", snapshot)

	local instance = self.tree:getInstance(snapshot.id)
	if instance and not isAliveInstance(instance) then
		self.tree:removeById(snapshot.id)
		instance = nil
	end

	if not instance then
		if Config:get("LiveHydrate") then
			local addedSnapshot = self.client:getSnapshot(snapshot.id):expect()

			if addedSnapshot then
				instance = self:applyAddition(addedSnapshot, initial)
				Log.info("Live hydrated instance:", instance)
			end
		end

		if not instance then
			local err = Error.new(Error.NoInstanceUpdate, snapshot)
			Log.warn(err)

			return
		end
	end

	local defaultProperties

	if snapshot.meta then
		local meta = self.tree:getMeta(snapshot.id)

		if
			meta.keepUnknowns ~= snapshot.meta.keepUnknowns
			and (not snapshot.meta.keepUnknowns and not Config:get("KeepUnknowns"))
		then
			for _, child in instance:GetChildren() do
				if self.tree:getId(child) then
					continue
				end

				self:applyRemoval(child)
			end
		end

		self.tree:updateMeta(snapshot.id, snapshot.meta)
	end

	if
		snapshot.class
		or (snapshot.meta and snapshot.meta.meshSource and shouldReloadMesh(instance, snapshot.properties))
	then
		local newInstance

		if snapshot.class then
			if not Dom.isCreatable(snapshot.class) then
				warnNotCreatable(snapshot.class)
				return
			end

			newInstance = Instance.new(snapshot.class)
			defaultProperties = Dom.getDefaultProperties(snapshot.class)
		else
			newInstance = loadMesh(snapshot.meta.meshSource :: string)

			if not newInstance then
				return
			end

			defaultProperties = Dom.getDefaultProperties(newInstance.ClassName)
		end

		newInstance.Name = instance.Name

		for property in defaultProperties do
			local readSuccess, instanceValue = Dom.readProperty(instance, property)

			if readSuccess then
				local writeSuccess, reason = Dom.writeProperty(newInstance, property, instanceValue)

				if not writeSuccess then
					local err = Error.new(Error.WriteFailed, property, newInstance, reason.kind)
					Log.warn(err)
				end
			end
		end

		for _, child in instance:GetChildren() do
			child.Parent = newInstance
		end

		newInstance.Parent = instance.Parent
		instance.Parent = nil

		self.tree:updateInstance(snapshot.id, newInstance)

		instance = newInstance
	end

	if snapshot.name then
		instance.Name = snapshot.name
	end

	-- Ensure no duplicate sibling scripts/folders survive before writing script properties
	if instance.Parent and isFolderOrScriptClass(instance.ClassName) then
		self:deduplicateSiblings(instance.Parent, instance, instance.Name, instance.ClassName)
		if instance:IsA("LuaSourceContainer") then
			self:deduplicateAncestorFolders(instance.Parent)
		end
	end

	if snapshot.properties then
		if initial then
			for property, value in snapshot.properties do
				local decodeSuccess, decodedValue = Dom.EncodedValue.decode(value)

				if not decodeSuccess then
					local err = Error.new(Error.DecodeFailed, property, value)
					Log.warn(err)

					continue
				end

				local writeSuccess, reason = Dom.writeProperty(instance, property, decodedValue)

				if not writeSuccess then
					local err = Error.new(Error.WriteFailed, property, instance, reason.kind)
					Log.warn(err)
				end
			end
		else
			for property, default in (defaultProperties or Dom.getDefaultProperties(instance.ClassName)) do
				local value = snapshot.properties[property]

				if value then
					local decodeSuccess, snapshotValue = Dom.EncodedValue.decode(value)

					if not decodeSuccess then
						local err = Error.new(Error.DecodeFailed, property, value)
						Log.warn(err)

						continue
					end

					local writeSuccess, reason = Dom.writeProperty(instance, property, snapshotValue)

					if not writeSuccess then
						local err = Error.new(Error.WriteFailed, property, instance, reason.kind)
						Log.warn(err)
					end
				else
					local _, defaultValue = Dom.EncodedValue.decode(default)
					local writeSuccess, reason = Dom.writeProperty(instance, property, defaultValue)

					if not writeSuccess then
						local err = Error.new(Error.WriteFailed, property, instance, reason.kind)
						Log.warn(err)
					end
				end
			end
		end
	end

	return instance
end

function WriteProcessor:applyRemoval(object: Types.Ref | Instance, initial: boolean?): Instance?
	Log.trace("Applying removal of", object)

	if typeof(object) == "Instance" then
		if not Dom.isCreatable(object.ClassName) then
			return
		end

		self.tree:removeByInstance(object)
		object.Parent = nil
	else
		local instance = self.tree:getInstance(object)

		if not instance then
			local err = Error.new(Error.NoInstanceRemove, object)
			Log.warn(err)

			return
		end

		if not Dom.isCreatable(instance.ClassName) then
			local err = Error.new(Error.NotRemovable, instance.ClassName)
			Log.warn(err)

			return
		end

		self.tree:removeById(object)
		instance.Parent = nil

		object = instance
	end

	return object
end

return WriteProcessor
