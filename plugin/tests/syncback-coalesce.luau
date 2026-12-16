-- One syncback interval can contain repeated edits, adds and removes for
-- the same ref. Only the last event *within each kind* survives.
local Changes = require(ref("Changes"))

local function id(n)
	local value = buffer.create(16)
	buffer.writeu32(value, 0, n)
	return value
end

local changes = Changes.new()
local last = { id = id(1), name = "new" }
local second = { id = id(2), name = "second" }
local removed = id(1)
local old = { id = id(1), name = "old" }
changes:join({ additions = { old }, updates = { old, second }, removals = { id(1), id(2) } })
changes:join({ additions = { second, last }, updates = { old, last }, removals = { id(1), removed } })
changes:coalesce()
assert(changes:total() == 6)
assert(changes.additions[1] == second and changes.additions[2] == last)
assert(changes.updates[1] == second and changes.updates[2] == last)
assert(buffer.readu32(changes.removals[1], 0) == 2 and changes.removals[2] == removed)

-- Long overlapping moves and a run of adjacent duplicates must stay dense.
local mixed = Changes.new()
for i = 1, 256 do
	mixed:remove(id(i))
end
mixed:remove(id(1))
mixed:coalesce()
for i = 1, 256 do
	assert(buffer.readu32(mixed.removals[i], 0) == i % 256 + 1)
end
assert(mixed:total() == 256)
local duplicate = Changes.new()
for _ = 1, 256 do
	duplicate:update(old)
end
duplicate:coalesce()
assert(duplicate:total() == 1 and duplicate.updates[1] == old)
