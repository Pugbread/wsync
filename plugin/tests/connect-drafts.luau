-- Use one DataModel from module load through the synchronous initial pass.
local game = Fakes.installGlobals()
local Tree = require(ref("Tree"))
local Processor = require(ref("Processor"))
local generateRef = require(ref("generateRef"))
local Scope = require(ref("SyncScope"))
Scope.set("code")

local folder = Fakes.new("ReplicatedStorage", nil, game)
local ignored = Fakes.new("ModuleScript", "Same", folder)
local first = Fakes.new("ModuleScript", "Same", folder)
local middle = Fakes.new("Folder", "Same", folder)
local last = Fakes.new("ModuleScript", "Same", folder)
local unrelated = Fakes.new("Part", "Single", folder)
local single = Fakes.new("ModuleScript", "Single", folder)
local extra = Fakes.new("ModuleScript", "Single", folder)
local function node(name, class, source)
	local properties = if source then { Source = { String = source } } else {}
	return { name = name, class = class, id = generateRef(), meta = {}, properties = properties, children = {} }
end
local root = node("game", "DataModel")
local service = node("ReplicatedStorage", "ReplicatedStorage")
local a = node("Same", "ModuleScript", "draft-a")
local b = node("Same", "ModuleScript", "draft-b")
local other = node("Same", "Folder")
local only = node("Single", "ModuleScript", "")
root.children = { service }
service.children = { only, a, other, b }

local editor = Fakes.services.ScriptEditorService
local sources = {
	[ignored] = "--!ignoresync\nreturn 1",
	[first] = "draft-a",
	[last] = "draft-b",
	[single] = "",
	[extra] = "extra",
}
local seen, fallback = {}, nil
function editor:GetEditorSource(instance)
	assert(not seen[instance], "read an editor draft twice in one pass")
	seen[instance] = true
	if instance == fallback then
		error("editor unavailable")
	end
	return assert(sources[instance])
end
local fallbackReads = 0
Fakes.Dom.readProperty = function(instance, property)
	assert(instance == fallback and property == "Source", "re-read source through the DOM")
	fallbackReads += 1
	return true, sources[instance]
end

local function connect(priority)
	seen = {}
	local tree = Tree.new()
	local processor = Processor.new(tree, {})
	local changes = processor:init(root, priority)
	assert(tree:getInstance(a.id) == first and tree:getInstance(b.id) == last)
	assert(tree:getInstance(other.id) == middle and tree:getInstance(only.id) == single)
	assert(not tree:isTracked(unrelated) and not tree:isTracked(extra))
	assert(not tree:isTracked(ignored) and processor.read.excluded[ignored])
	assert(seen[first] and seen[last] and seen[single] and seen[ignored])
	if Scope.isRojo() then
		assert(
			#changes.additions == 0
				and #changes.removals == 2
				and changes.removals[1] == unrelated
				and changes.removals[2] == extra
		)
	elseif priority ~= "None" then
		assert(#changes.additions == 0 and #changes.removals == 1 and changes.removals[1] == extra)
	end
	return changes
end
assert(#connect("Client").updates == 0)
sources[first], sources[last], sources[single] = "new a", "new b", "new single"
local changed = connect("Server")
-- Updates follow Studio order even when disk lists Single first.
assert(#changed.updates == 3)
assert(changed.updates[1].id == a.id and changed.updates[2].id == b.id and changed.updates[3].id == only.id)
assert(changed.updates[3].properties.Source.String == "")
assert(connect("None"):isEmpty() and not seen[extra])
fallback = first
assert(#connect("Client").updates == 3 and fallbackReads == 1)
fallback = nil
only.properties = {}
local reset = connect("Server")
assert(reset.updates[3].properties.Source.String == "")
Scope.set("rojo")
assert(#connect("Client").updates == 2)
