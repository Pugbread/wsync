-- A verify snapshot is local to one connection, one set of roots and one
-- forward traversal. Uncached requests continue to see the live tree.
local gm = Fakes.installGlobals()
local Bulk = require(ref("Bulk"))
local Sync = require(ref("SyncOps"))
local Hex = require(ref("Hex"))
local Scope = require(ref("SyncScope"))
local Sha256 = require(ref("Sha256"))
local timers = {}
local waits = 0
task = {
	wait = function()
		waits += 1
	end,
	delay = function(seconds, callback, id)
		assert(seconds == 30)
		table.insert(timers, function()
			callback(id)
		end)
	end,
}
local root = Fakes.new("Folder", "Root", gm)
local nest = Fakes.new("Folder", "Nested", root)
local a = Fakes.new("ModuleScript", "First", nest)
local b = Fakes.new("ModuleScript", "Second", nest)
local c = Fakes.new("Script", "Third", root)
local excluded = Fakes.new("Folder", "Ignore", root)
Fakes.new("ModuleScript", "Ignored", excluded)
Fakes.new("Folder", "Y", root)
Fakes.new("Folder", "X", root)
Fakes.new("Folder", "X", root)
Fakes.new("Folder", "Y", root)
Fakes.new("Part", "Clutter", root)
Fakes.new("Part", "Clutter", root)
local rootRef = string.rep("a", 32)
local firstRef = string.rep("b", 32)
local tracked = { [rootRef] = root, [firstRef] = a }
local refs = { [root] = Hex.decode(rootRef), [a] = Hex.decode(firstRef) }
local visits = 0
local session = {
	getInstanceForRef = function(id)
		return tracked[Hex.encode(id)]
	end,
	getRefForInstance = function(instance)
		return refs[instance]
	end,
	isExcluded = function(instance)
		visits += 1
		return instance == excluded
	end,
}
Bulk.attach(session)

local roots = { { ref = rootRef } }
local function first()
	return Sync.ops.verify_tree({ roots = roots, snapshot = true, limit = 1 })
end
local function following(token, offset, otherRoots)
	return Sync.ops.verify_tree({ roots = otherRoots or roots, offset = offset or 1, limit = 1, pageToken = token })
end
local firstPage = first()
assert(firstPage.total == 3 and #firstPage.scripts == 1)
assert(firstPage.scripts[1].ref == firstRef and firstPage.scripts[1].parentRef == rootRef)
assert(firstPage.scripts[1].path == "Root/Nested/First")
assert(#firstPage.duplicates == 2)
assert(firstPage.duplicates[1].name == "Y" and firstPage.duplicates[2].name == "X")
local token = assert(firstPage.pageToken)
local initialVisits = visits
b.Name = "Renamed"
assert(following(token, 1, { { ref = firstRef } }).stalePage)
assert(following(token, 2).stalePage)
local second = following(token)
assert(second.scripts[1].path == "Root/Nested/Second" and #second.duplicates == 0)
assert(second.scripts[1].parentRef == rootRef)
assert(following(token).stalePage)
assert(following(token, 2).scripts[1].path == "Root/Third")
assert(visits == initialVisits and following(token, 3).stalePage)
local fresh = following(nil)
assert(fresh.scripts[1].path == "Root/Nested/Renamed" and #fresh.duplicates == 0)
assert(fresh.pageToken == nil and fresh.total == 3)
local old, current = first(), first()
assert(following(old.pageToken).stalePage)
timers[#timers - 1]()
assert(following(current.pageToken).scripts[1].path == "Root/Nested/Renamed")
timers[#timers]()
assert(following(current.pageToken, 2).stalePage)
local before = first()
Bulk.onTransportDisconnect()
assert(following(before.pageToken).stalePage)
before = first()
Bulk.detach()
Bulk.attach(session)
assert(following(before.pageToken).stalePage)
before = first()
Scope.set("code")
assert(following(before.pageToken).stalePage)
assert(first().nodes == firstPage.nodes - 2)
Scope.reset()
local missing =
	Sync.ops.verify_tree({ roots = { roots[1], { ref = string.rep("0", 32) } }, snapshot = true, limit = 1 })
assert(#missing.missingRoots == 1 and missing.pageToken == nil)
local noRows = Sync.ops.verify_tree({ roots = roots, limit = 0, snapshot = true })
assert(#noRows.scripts == 0 and noRows.total == 3 and noRows.pageToken == nil)
local empty = Sync.ops.verify_tree({ roots = roots, offset = 4, limit = 2 })
assert(#empty.scripts == 0 and empty.total == 3)
Sync.LIMITS.treeMaxNodes = 3
local cut = first()
assert(cut.truncated and cut.total == 1 and cut.pageToken == nil)

-- Force a tiny budget to observe real hash work without scheduler delays.
Sync.LIMITS.hashYieldBytes = 4
a.Source = "aa\r\nbb"
local editor = "aa\nbb"
local reads = 0
Fakes.services.ScriptEditorService.GetEditorSource = function(_, instance)
	assert(instance == a)
	reads += 1
	return editor
end
local function verify()
	return Sync.ops.verify_sources({
		entries = { { ref = firstRef, sha256 = Sha256.hash("aa\nbb"), bytes = 5 } },
	}).results[1]
end
local result = verify()
assert(result.match and result.draft == nil and waits == 1)
assert(verify().match and waits == 1 and reads == 2)
editor = "aa\ncc"
result = verify()
assert(not result.match and result.draft.bytes == 5 and waits == 2)
editor = "longer"
assert(not verify().match and waits == 2 and reads == 4)
editor = "aa\ncc"
assert(not verify().match and waits == 2 and reads == 5)
Bulk.detach()
