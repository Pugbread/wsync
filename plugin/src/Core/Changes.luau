local WSync = script:FindFirstAncestor("WSync")

local Types = require(WSync.Types)

local Changes = {}
Changes.__index = Changes

function Changes.new()
	local self = {
		additions = {} :: { Types.AddedSnapshot },
		updates = {} :: { Types.UpdatedSnapshot },
		removals = {} :: { Types.Ref | Instance },
	}

	return setmetatable(self, Changes)
end

function Changes:add(snapshot: Types.Snapshot, parent: Types.Ref?)
	local addedSnapshot = snapshot
	addedSnapshot.parent = parent or addedSnapshot.parent

	table.insert(self.additions, addedSnapshot)
end

function Changes:update(snapshot: Types.UpdatedSnapshot)
	table.insert(self.updates, snapshot)
end

function Changes:remove(object: Types.Ref | Instance)
	table.insert(self.removals, object)
end

function Changes:join(other: Types.Changes)
	table.move(other.additions, 1, #other.additions, #self.additions + 1, self.additions)
	table.move(other.updates, 1, #other.updates, #self.updates + 1, self.updates)
	table.move(other.removals, 1, #other.removals, #self.removals + 1, self.removals)
end

-- Resolve duplicates once per flush. Scanning backwards keeps the last
-- event for each ref, in the order those last events arrived. Buffer keys
-- must compare by bytes even if each event supplied a different buffer.
local function keepLast(items: { any }, removals: boolean)
	local count = #items
	if count < 2 then
		return
	end

	local seen = {}
	local first = count + 1
	for i = count, 1, -1 do
		local item = items[i]
		local id = if removals then item else item.id
		local key = if typeof(id) == "buffer" then buffer.tostring(id) else id
		if not seen[key] then
			seen[key] = true
			first -= 1
			if first ~= i then
				items[first] = item
			end
		end
	end

	if first > 1 then
		table.move(items, first, count, 1)
		for i = count - first + 2, count do
			items[i] = nil
		end
	end
end

function Changes:coalesce()
	keepLast(self.additions, false)
	keepLast(self.updates, false)
	keepLast(self.removals, true)
end

function Changes:total(): number
	return #self.additions + #self.updates + #self.removals
end

function Changes:isEmpty(): boolean
	return self:total() == 0
end

function Changes.Total(changes: Types.Changes): number
	return #changes.additions + #changes.updates + #changes.removals
end

return Changes
