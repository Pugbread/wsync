-- A folder deleted on disk takes its scripts out of Studio, never the models
-- beside them: code scope only syncs folders and scripts, and with several
-- places sharing one set of files the deletion may have happened in another
-- place, which has no say over what this one keeps in its own folder. Runs the
-- real Processor and Tree; `Fakes`, `ref` and `require` arrive from
-- harness/loader.luau.

local Tree = require(ref("Tree"))
local Processor = require(ref("Processor"))
local SyncScope = require(ref("SyncScope"))
local Policy = require(ref("Policy"))
local generateRef = require(ref("generateRef"))

local failures = 0
local checks = 0

local function expect(condition: boolean, label: string)
	checks += 1

	if condition then
		print(`  ok    {label}`)
	else
		failures += 1
		print(`  FAIL  {label}`)
	end
end

local transport = {
	getSnapshot = function()
		error("removals never fetch a snapshot")
	end,
}

--- ReplicatedStorage/Maps (Folder): a script, a nested folder of scripts only,
--- and, when asked for, a nested folder holding a model
local function session(withModel: boolean)
	local game = Fakes.installGlobals()
	local replicated = Fakes.new("ReplicatedStorage", nil, game)
	local maps = Fakes.new("Folder", "Maps", replicated)
	local loader = Fakes.new("ModuleScript", "Loader", maps)
	local code = Fakes.new("Folder", "Code", maps)
	local helper = Fakes.new("ModuleScript", "Helper", code)
	local arena = Fakes.new("Folder", "Arena", maps)
	local spawner = Fakes.new("ModuleScript", "Spawner", arena)
	local model = if withModel then Fakes.new("Part", "Island", arena) else nil

	local tree = Tree.new()

	for _, instance in { game, replicated, maps, loader, code, helper, arena, spawner } do
		tree:insertInstance(instance, generateRef(), { keepUnknowns = false })
	end

	local processor = Processor.new(tree, transport)

	return {
		maps = maps,
		loader = loader,
		code = code,
		arena = arena,
		spawner = spawner,
		model = model,
		replicated = replicated,
		tree = tree,
		delete = function()
			processor:applyChanges({ additions = {}, updates = {}, removals = { tree:getId(maps) } })
		end,
	}
end

print("scenario: the deleted folder holds a model")
do
	SyncScope.set("code")
	local s = session(true)
	s.delete()

	expect(s.maps.Parent == s.replicated, "the folder stays")
	expect(s.arena.Parent == s.maps, "so does the folder the model is in")
	expect(s.model.Parent == s.arena, "and the model")
	expect(s.loader.Parent == nil, "its script is gone")
	expect(s.spawner.Parent == nil, "so is the script beside the model")
	expect(s.code.Parent == nil, "a nested folder of scripts only is gone")
	expect(s.tree:getId(s.maps) == nil and s.tree:getId(s.spawner) == nil, "nothing under it stays tracked")
end

print("scenario: the deleted folder holds scripts only")
do
	SyncScope.set("code")
	local s = session(false)
	s.delete()

	expect(s.maps.Parent == nil, "the whole folder is removed")
end

print("scenario: full scope")
do
	SyncScope.set("full")
	local s = session(true)
	s.delete()

	expect(s.maps.Parent == nil, "every class syncs there, so the removal means the whole folder")
end

SyncScope.reset()

print("rule: a daemon that names its places only matches those")
do
	local lobby = { gameId = 1, placeIds = { 10 } }
	local any = { gameId = 1, placeIds = {} }

	expect(Policy.rankHello(lobby, { gameId = 1, placeId = 10 }) == Policy.MATCH_EXACT, "its own place")
	expect(Policy.rankHello(lobby, { gameId = 1, placeId = 11 }) == Policy.MATCH_NONE, "another place of the game")
	expect(Policy.rankHello(any, { gameId = 1, placeId = 11 }) == Policy.MATCH_GAME, "a daemon naming none takes any")
end

if failures > 0 then
	error(`{failures} of {checks} checks failed`)
end

print(`all {checks} checks passed`)
