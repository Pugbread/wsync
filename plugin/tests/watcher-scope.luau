-- Code-scoped connections follow the same parent boundary as onAdd.
local Tree = require(ref("Tree"))
local Watcher = require(ref("Watcher"))
local Read = require(ref("Read"))
local Scope = require(ref("SyncScope"))
local generateRef = require(ref("generateRef"))
local gm = Fakes.installGlobals()
local root = Fakes.new("ReplicatedStorage", "Root", gm)
local decor = Fakes.new("Part", "Decor", root)
local untouched = Fakes.new("ModuleScript", "BehindDecor", decor)
local mapped = Fakes.new("Part", "Mapped", root)
local code = Fakes.new("Folder", "Scripts", mapped)
local marked = Fakes.new("ModuleScript", "Temporary", code)
marked:SetAttribute("AvoidSync", true)

local tree = Tree.new()
for _, instance in { root, mapped, code } do
	tree:insertInstance(instance, generateRef(), { keepUnknowns = false })
end
local reader = Read.new(tree)
reader:markExcluded(marked)
local watcher = Watcher.new(function(instance)
	return tree:getId(instance) ~= nil
end)
local changes = {}
watcher.signal:Connect(function(event)
	table.insert(changes, reader:onEvent(event))
end)
Scope.set("code")
watcher:start({ root })
assert(root.ChildAdded:liveCount() == 1 and mapped.ChildAdded:liveCount() == 1)
assert(code.Changed:liveCount() == 1 and marked.Changed:liveCount() == 1)
assert(decor.Changed:liveCount() == 0 and untouched.Changed:liveCount() == 0)
decor.Name = "NewDecor"
untouched.Source = "return 1"
watcher:__onChanged(untouched, "Tags")
local other = Fakes.new("Part", "Another", root)
assert(other.ChildAdded:liveCount() == 0)
other.Parent = nil
assert(#changes == 0)

marked:SetAttribute("AvoidSync", false)
assert(tree:getId(marked) ~= nil and #changes[1].additions == 1)
untouched.Parent = code
assert(untouched.Changed:liveCount() == 1 and #changes[2].additions == 1)
untouched.Parent = decor
assert(untouched.Changed:liveCount() == 0 and #changes[3].removals == 1)
assert(tree:getId(untouched) == nil)
untouched.Parent = code
assert(untouched.Changed:liveCount() == 1 and #changes[4].additions == 1)

-- The write processor inserts a mapped instance before parenting it.
local arriving = Fakes.new("Part", "Explicit")
tree:insertInstance(arriving, generateRef(), { keepUnknowns = false })
arriving.Parent = root
assert(arriving.ChildAdded:liveCount() == 1)
local source = Fakes.new("ModuleScript", "Carried", arriving)
assert(tree:getId(source) ~= nil)
watcher:restart({ root })
assert(source.Changed:liveCount() == 1 and other.Changed:liveCount() == 0)
watcher:stop()
assert(source.Changed:liveCount() == 0 and root.ChildAdded:liveCount() == 0)

Scope.reset()
watcher:start({ root })
assert(decor.Changed:liveCount() == 1 and source.Changed:liveCount() == 1)
watcher:stop()
assert(next(watcher.connections) == nil)
