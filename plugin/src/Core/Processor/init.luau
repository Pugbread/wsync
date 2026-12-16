local WSync = script:FindFirstAncestor("WSync")

local Dom = require(WSync.Lib.Dom)

local Log = require(WSync.Log)
local Types = require(WSync.Types)
local Config = require(WSync.Config)
local SyncScope = require(WSync.SyncScope)
local equals = require(WSync.Helpers.equals)

local Error = require(script.Parent.Error)
local Changes = require(script.Parent.Changes)
local SourceWatch = require(script.Parent.SourceWatch)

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

local Processor = {}
Processor.__index = Processor

function Processor.new(tree, transport)
	-- Both halves report to it: what was pushed, and what was applied
	local sources = SourceWatch.new(tree)
	local read = ReadProcessor.new(tree, sources)

	local self = {
		tree = tree,
		sources = sources,
		read = read,
		-- The write processor announces a class swap's moves to the read
		-- processor, so syncback does not push them back as deletions
		write = WriteProcessor.new(tree, transport, read, sources),
	}

	return setmetatable(self, Processor)
end

-- Stable compaction keeps the order without searching and shifting the
-- entire array for every change beneath a package.
local function filterPackages(items, instanceFor)
	local kept = 0
	for _, item in items do
		local instance = instanceFor(item)
		if not instance or not isPackageDescendant(instance) then
			kept += 1
			items[kept] = item
		end
	end
	for i = #items, kept + 1, -1 do
		items[i] = nil
	end
end

function Processor:init(snapshot: Types.Snapshot, initialSyncPriority: string): Types.Changes
	Log.trace("Hydrating initial snapshot..")

	-- This synchronous pass is the only owner of the inspected drafts
	-- and child arrays. Re-pairing alone never retains either.
	local inspected = if initialSyncPriority ~= "None" then { sources = {}, children = {}, excluded = {} } else nil
	self:hydrate(snapshot, game, inspected)

	if initialSyncPriority == "None" then
		return Changes.new()
	end

	Log.trace("Diffing initial snapshot..")

	local changes = Changes.new()

	for _, child in snapshot.children do
		self:diff(child, snapshot.id, initialSyncPriority == "Client", changes, inspected)
	end

	if initialSyncPriority == "Server" and not Config:get("OverridePackages") then
		filterPackages(changes.additions, function(addition)
			return self.tree:getInstance(addition.parent)
		end)
		filterPackages(changes.updates, function(update)
			return self.tree:getInstance(update.id)
		end)
		filterPackages(changes.removals, function(instance)
			return instance
		end)
	end

	return changes
end

type Inspected = {
	sources: { [Instance]: string },
	excluded: { [Instance]: boolean },
	children: { [Instance]: { Instance } },
}

function Processor:hydrate(snapshot: Types.Snapshot, instance: Instance, inspected: Inspected?)
	self.tree:insertInstance(instance, snapshot.id, snapshot.meta)

	if #snapshot.children == 0 then
		return
	end

	-- A unique name needs just its disk index. Allocate class queues
	-- only for duplicates. Consume matches in Studio order and hydrate in
	-- disk order, skipping ignored instances without consuming a match.
	local wanted = {}
	for index, entry in snapshot.children do
		local classes = wanted[entry.name]
		if not classes then
			wanted[entry.name] = index
			continue
		end
		if type(classes) == "number" then
			classes = { [snapshot.children[classes].class] = { first = 1, classes } }
			wanted[entry.name] = classes
		end
		local queue = classes[entry.class]
		if not queue then
			queue = { first = 1 }
			classes[entry.class] = queue
		end
		table.insert(queue, index)
	end

	local matched = table.create(#snapshot.children)
	local children = instance:GetChildren()
	if inspected then
		inspected.children[instance] = children
	end
	for _, child in children do
		local classes = wanted[child.Name]
		if not classes then
			continue
		end
		local queue, index
		if type(classes) == "number" then
			if snapshot.children[classes].class ~= child.ClassName then
				continue
			end
			index = classes
		else
			queue = classes[child.ClassName]
			index = queue and queue[queue.first]
			if not index then
				continue
			end
		end

		local excluded, source = ReadProcessor.isExcluded(child)
		if excluded then
			self.read:markExcluded(child)
			if inspected then
				inspected.excluded[child] = true
			end
			continue
		end
		if inspected and source then
			inspected.sources[child] = source
		end
		matched[index] = child
		if queue then
			queue.first += 1
		else
			wanted[child.Name] = nil
		end
	end

	for index, entry in snapshot.children do
		if matched[index] then
			self:hydrate(entry, matched[index], inspected)
		end
	end
end

function Processor:diff(
	snapshot: Types.Snapshot,
	parent: Types.Ref,
	clientPriority: boolean,
	batch: Types.Changes?,
	inspected: Inspected?
): Types.Changes
	-- Descendants append directly to the same batch in traversal order.
	local changes = batch or Changes.new()

	-- Code scope (Design §7.0): only the four allowlisted classes enter the
	-- connect diff. A code-scope daemon never serves anything else, so this
	-- is defensive on the snapshot side; the removal side below is the load-
	-- bearing half.
	local codeScope = SyncScope.isCode()

	local instance = self.tree:getInstance(snapshot.id)

	-- Check if snapshot is new
	if not instance then
		if not codeScope or SyncScope.isCodeClass(snapshot.class) then
			changes:add(snapshot, parent)
		end

		return changes
	end

	-- Diff properties, find updated ones. On code scope only allowlisted
	-- classes carry properties into the diff — the tracked exceptions are the
	-- service roots, which map as plain directories and must never produce
	-- reset-to-default update entries (Design §7.0).
	if
		(not codeScope or SyncScope.isCodeClass(instance.ClassName))
		and (not clientPriority or ReadProcessor.shouldSyncProperties(instance))
	then
		local updatedProperties = {}
		local source = inspected and inspected.sources[instance]

		for property, default in Dom.getDefaultProperties(instance.ClassName) do
			local value = snapshot.properties[property]

			-- On Rojo scope a property disk does not name is left alone.
			if not value and not SyncScope.resetsUnnamedProperties() then
				continue
			end

			local readSuccess, instanceValue
			if property == "Source" and source ~= nil then
				readSuccess, instanceValue = true, source
			else
				readSuccess, instanceValue = Dom.readProperty(instance, property)
			end
			if not readSuccess then
				Log.warn(Error.new(Error.ReadFailed, property, instance, instanceValue.kind))
				continue
			end

			local encoded = value or default
			local decodeSuccess, snapshotValue = Dom.EncodedValue.decode(encoded)
			if value and not decodeSuccess then
				Log.warn(Error.new(Error.DecodeFailed, property, value))
				continue
			end

			if not equals(instanceValue, snapshotValue) then
				updatedProperties[property] = encoded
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

	local children = (inspected and inspected.children[instance]) or instance:GetChildren()
	if #children == 0 and #snapshot.children == 0 then
		return changes
	end

	-- Use the paired object directly. A buffer round trip per child would
	-- allocate another ref and re-encode it just to look it up again.
	local byInstance = {}
	for _, child in snapshot.children do
		local paired = self.tree:getInstance(child.id)
		if paired then
			byInstance[paired] = child
		elseif not codeScope or SyncScope.isCodeClass(child.class) then
			changes:add(child, snapshot.id)
		end
	end

	-- Diff instance children, find removed ones. On code scope the allowlist
	-- alone decides (Design §7.0): unknown code-class children always enter
	-- the diff as Studio-only entries — the daemon writes them to disk, never
	-- the reverse — while every other class stays out structurally (the
	-- KeepUnknowns guarantee).
	for _, child in children do
		local childSnapshot = byInstance[child]

		if childSnapshot then
			self:diff(childSnapshot, snapshot.id, clientPriority, changes, inspected)
		elseif codeScope and not SyncScope.isCodeClass(child.ClassName) then
			-- A mapped container went through the paired branch above.
			-- Other non-code objects cannot enter this projection.
			continue
		elseif (inspected and inspected.excluded[child]) or self.tree:isTracked(child) then
			-- Matched elsewhere or already excluded during this pass.
			continue
		elseif ReadProcessor.isExcluded(child) then
			-- `AvoidSync` / `--!ignoresync` (SyncScope): not Studio-only
			-- content for the daemon to write out — the instance is in
			-- Studio alone on purpose
			self.read:markExcluded(child)
		else
			-- A Studio-only child. On code scope that means "the daemon writes
			-- it to disk", never "delete it from Studio", so whether Roblox
			-- could recreate the class is beside the point — and demanding it
			-- silently skipped the `StarterPlayerScripts` /
			-- `StarterCharacterScripts` containers, which are NotCreatable
			-- singletons, taking every script beneath them out of the diff with
			-- them. Full scope can still reverse a removal back into Studio, so
			-- there the class must stay creatable.
			local studioOnly = codeScope
				or (
					(clientPriority or not (snapshot.meta.keepUnknowns or Config:get("KeepUnknowns")))
					and Dom.isCreatable(child.ClassName)
				)

			if studioOnly then
				changes:remove(child)
			end
		end
	end

	return changes
end

--- Apply daemon changes to Studio, then hold the exclusion line on what
--- arrived: the write processor tracks whatever it creates or updates, and an
--- arrival carrying `AvoidSync` or `--!ignoresync` (SyncScope) must not stay
--- tracked — it would sync both ways until its next marker edit in Studio.
--- The marker itself is what the daemon sent, so the untracking is silent:
--- no removal goes back, the file just becomes a stale copy (disk-only at
--- the next connect, where Studio-first moves it to the backlog).
---
--- Both passes are isolated per change, like the write processor's own
--- (WriteProcessor:applyChanges): one arrival that cannot be checked is
--- logged and left alone, and the batch — and the session — carry on.
function Processor:applyChanges(changes: Types.Changes, initial: boolean?)
	self.write:applyChanges(changes, initial)

	local function excludeArrivals(id: Types.Ref)
		local ok, err = pcall(function()
			self.read:excludeArrivals(self.tree:getInstance(id))
		end)

		if not ok then
			Log.warn("Failed to check an arrival from the server for exclusion markers:", id, err)
		end
	end

	for _, snapshot in changes.additions do
		excludeArrivals(snapshot.id)
	end

	for _, snapshot in changes.updates do
		excludeArrivals(snapshot.id)
	end
end

function Processor:reverseChanges(changes: Types.Changes): Types.Changes
	Log.trace("Reversing changes..")

	local reversed = Changes.new()

	for _, snapshot in changes.additions do
		reversed:remove(snapshot.id)
	end

	for _, snapshot in changes.updates do
		snapshot = self.read:onChange(self.tree:getInstance(snapshot.id))

		if snapshot then
			reversed:update(snapshot)
		end
	end

	for _, instance in changes.removals do
		local snapshot = self.read:onAdd(instance)

		if snapshot then
			reversed:add(snapshot)
		end
	end

	return reversed
end

return Processor
