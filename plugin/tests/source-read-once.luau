-- Marker checks, live events, connect manifests and bulk captures use the
-- editor text of this operation, even if the next read would be different.
local gm = Fakes.installGlobals()
local Tree = require(ref("Tree"))
local Read = require(ref("Read"))
local Hex = require(ref("Hex"))
local Bulk = require(ref("Bulk"))
local Hash = require(ref("Sha256"))
local Base64 = require(ref("Base64"))
local Divergence = require(ref("Divergence"))
local tree = Tree.new()
local reader = Read.new(tree)
local root = Fakes.new("Folder", "Root", gm)
local rootRef = string.rep("a", 32)
tree:insertInstance(root, Hex.decode(rootRef), {})
local a = Fakes.new("ModuleScript", "Live", root)
a.Source = "return 'committed'"
local draft = "return 'draft'"
local reads = 0
local rawReads = 0
Fakes.services.ScriptEditorService.GetEditorSource = function(_, instance)
	assert(instance == a)
	reads += 1
	if draft == nil then
		error("unavailable")
	end
	local text = draft
	draft = "unexpected second read"
	return text
end
local raw = Fakes.Dom.readProperty
Fakes.Dom.readProperty = function(instance, property)
	if property == "Source" then
		rawReads += 1
	end
	return raw(instance, property)
end
local add = reader:onEvent({ kind = "Add", instance = a })
assert(add.additions[1].properties.Source.String == "return 'draft'" and reads == 1 and rawReads == 0)
draft = "return 2"
local change = reader:onEvent({ kind = "Change", instance = a, property = "Source" })
assert(change.updates[1].properties.Source.String == "return 2" and reads == 2 and rawReads == 0)
draft = "return 3"
change = reader:onEvent({ kind = "Change", instance = a, property = "Attributes" })
assert(change.updates[1].properties.Source.String == "return 3" and reads == 3 and rawReads == 0)
draft = nil
change = reader:onEvent({ kind = "Change", instance = a, property = "Source" })
assert(change.updates[1].properties.Source.String == a.Source and reads == 4 and rawReads == 1)

local env = Divergence.new(tree, "localhost", 0):__buildEnv()
draft = "return 4\r\n"
local entries, truncated = env.descendantsOf(root)
assert(not truncated and #entries == 1 and reads == 5)
assert(entries[1].sourceSha256 == Hash.hash("return 4\n"))
Bulk.attach({
	getInstanceForRef = function(id)
		return tree:getInstance(id)
	end,
	getRefForInstance = function(instance)
		return tree:getId(instance)
	end,
	isExcluded = Read.isExcluded,
	shouldSyncProperties = Read.shouldSyncProperties,
	snapshotProperties = Read.snapshotProperties,
})
draft = "return 5\r\n"
local pod = Bulk.ops.read_subtree({ ref = rootRef }).snapshot
local id = pod.children[1].id
assert(pod.sources[id].sha256 == Hash.hash("return 5\r\n") and reads == 6)
local part = Bulk.ops.source_read({ ref = id, offset = 0, maxLen = 1024 })
assert(Base64.decode(part.data) == "return 5\r\n" and reads == 6)
draft = "--!ignoresync\nreturn 6"
pod = Bulk.ops.read_subtree({ ref = rootRef }).snapshot
assert(#pod.children == 0 and pod.sources == nil and reads == 7)
a:SetAttribute("AvoidSync", true)
pod = Bulk.ops.read_subtree({ ref = rootRef }).snapshot
assert(#pod.children == 0 and reads == 7)
Bulk.detach()
