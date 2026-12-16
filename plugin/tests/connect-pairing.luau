-- Connect must pair by name and class, preserving the order of duplicates
-- even when Studio's child order differs from the disk snapshot.
local Tree = require(ref("Tree"))
local Processor = require(ref("Processor"))
local generateRef = require(ref("generateRef"))
local SyncScope = require(ref("SyncScope"))

local game = Fakes.installGlobals()
SyncScope.set("code")
local parent = Fakes.new("ReplicatedStorage", nil, game)
local ignored = Fakes.new("ModuleScript", "X", parent)
ignored:SetAttribute(SyncScope.AVOID_SYNC_ATTRIBUTE, true)
local first = Fakes.new("ModuleScript", "X", parent)
local other = Fakes.new("Folder", "X", parent)
local second = Fakes.new("ModuleScript", "X", parent)
local extra = Fakes.new("ModuleScript", "StudioOnly", other)

local function node(name, class, children)
	return { name = name, class = class, id = generateRef(), meta = {}, properties = {}, children = children or {} }
end

local a = node("X", "ModuleScript")
local b = node("X", "ModuleScript")
local missing = node("DiskOnly", "ModuleScript")
local folder = node("X", "Folder", { missing })
local service = node("ReplicatedStorage", "ReplicatedStorage", { folder, a, b })
local root = node("game", "DataModel", { service })
local tree = Tree.new()
local processor = Processor.new(tree, {})
processor:hydrate(root, game)
assert(tree:getInstance(a.id) == first and tree:getInstance(b.id) == second)
assert(tree:getInstance(folder.id) == other)
assert(tree:getId(ignored) == nil and processor.read.excluded[ignored])
local changes = processor:diff(service, root.id, true)
assert(#changes.additions == 1 and changes.additions[1].id == missing.id)
assert(changes.additions[1].parent == folder.id)
assert(#changes.removals == 1 and changes.removals[1] == extra)
assert(#changes.updates == 0)
