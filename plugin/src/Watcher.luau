--!strict
local CollectionService = game:GetService("CollectionService")

local WSync = script:FindFirstAncestor("WSync")

local Signal = require(WSync.Packages.Signal)

local SyncScope = require(WSync.SyncScope)
local Types = require(WSync.Types)
local Log = require(WSync.Log)

type Watcher = typeof(setmetatable(
	{} :: {
		isActive: boolean,
		codeOnly: boolean,
		isTracked: ((Instance) -> boolean)?,
		connections: { [Instance]: { RBXScriptConnection } },
		tagConnections: { [string | CollectionService]: { RBXScriptConnection } },
		signal: Signal.Signal,
	},
	{} :: WatcherImpl
))

type WatcherImpl = {
	__index: WatcherImpl,
	new: (isTracked: ((Instance) -> boolean)?) -> Watcher,
	start: (self: Watcher, rootInstances: { Instance }) -> (),
	stop: (self: Watcher) -> (),
	listen: (self: Watcher) -> Types.WatcherEvent,
	restart: (self: Watcher, instances: { Instance }) -> (),
	__connectEvents: (self: Watcher, instance: Instance) -> (),
	__disconnectEvents: (self: Watcher, instance: Instance) -> (),
	__watchTag: (self: Watcher, tag: string) -> (),
	__unwatchTag: (self: Watcher, tag: string) -> (),
	__onAdded: (self: Watcher, instance: Instance) -> (),
	__onChanged: (self: Watcher, instance: Instance, property: string) -> (),
	__onRemoved: (self: Watcher, instance: Instance) -> (),
}

local Watcher: WatcherImpl = {} :: WatcherImpl
Watcher.__index = Watcher

function Watcher.new(isTracked)
	return setmetatable({
		isActive = false,
		codeOnly = false,
		isTracked = isTracked,
		connections = {},
		tagConnections = {},
		signal = Signal.new(),
	}, Watcher)
end

function Watcher:start(rootInstances)
	Log.trace("Starting watcher..")

	self.isActive = true
	self.codeOnly = SyncScope.isCode() and self.isTracked ~= nil

	for _, instance in rootInstances do
		self:__connectEvents(instance)
	end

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

function Watcher:stop()
	Log.trace("Stopping watcher..")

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

-- Code scope only pushes children through tracked parents. An untracked
-- non-code branch therefore cannot emit a change. Keep explicit project
-- mappings regardless of class, and always connect the supplied roots.
local function watchChild(self: Watcher, child: Instance): boolean
	local tracked = self.isTracked
	return SyncScope.isCodeClass(child.ClassName) or tracked == nil or tracked(child)
end

function Watcher:__connectEvents(instance)
	if instance == workspace.CurrentCamera then
		return
	end

	-- Wiring is idempotent: an instance that arrives here already wired
	-- (re-added while its subtree was still connected) must not end up with
	-- two sets of connections, one of them unreachable by `stop`
	self:__disconnectEvents(instance)

	local connections = {}
	local isValue = instance:IsA("ValueBase")

	table.insert(
		connections,
		instance.ChildAdded:Connect(function(child)
			self:__onAdded(child)
		end)
	)

	table.insert(
		connections,
		instance.ChildRemoved:Connect(function(child)
			self:__onRemoved(child)
		end)
	)

	table.insert(
		connections,
		instance.Changed:Connect(function(property)
			if property ~= "Parent" then
				self:__onChanged(instance, isValue and "Value" or property)
			end
		end)
	)

	table.insert(
		connections,
		instance.AttributeChanged:Connect(function(_attribute)
			self:__onChanged(instance, "Attributes")
		end)
	)

	for _, tag in instance:GetTags() do
		self:__watchTag(tag)
	end

	self.connections[instance] = connections

	for _, child in instance:GetChildren() do
		if not self.codeOnly or watchChild(self, child) then
			self:__connectEvents(child)
		end
	end
end

function Watcher:__disconnectEvents(instance)
	local connections = self.connections[instance]

	if connections then
		for _, connection in connections do
			connection:Disconnect()
		end

		self.connections[instance] = nil
	end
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
	if self.codeOnly and not watchChild(self, instance) then
		return
	end

	self:__connectEvents(instance)

	self.signal:Fire({
		kind = "Add",
		instance = instance,
	})
end

function Watcher:__onChanged(instance, property)
	-- CollectionService tag signals are global, including skipped branches.
	if self.codeOnly and not self.connections[instance] then
		return
	end

	self.signal:Fire({
		kind = "Change",
		instance = instance,
		property = property,
	})
end

function Watcher:__onRemoved(instance)
	if self.codeOnly and not self.connections[instance] and not watchChild(self, instance) then
		return
	end

	-- The subtree leaves with it: a detached (not destroyed) instance keeps
	-- its connections alive, and a descendant edited while detached would
	-- otherwise report a change on an instance the tree no longer tracks.
	-- Re-adding the same objects wires them again from the top
	self:__disconnectEvents(instance)

	for _, descendant in instance:GetDescendants() do
		self:__disconnectEvents(descendant)
	end

	self.signal:Fire({
		kind = "Remove",
		instance = instance,
	})
end

return Watcher
