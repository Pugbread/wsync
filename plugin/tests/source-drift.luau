-- SourceWatch: scripts whose text drifted without a usable change event. A
-- missed Studio edit is pushed, a disk edit that never landed is applied again,
-- and neither is ever mistaken for the other — pushing a write that did not
-- take would put the old text back on disk. Runs the real Processor and Tree;
-- `Fakes`, `ref` and `require` arrive from harness/loader.luau.

local Tree = require(ref("Tree"))
local Processor = require(ref("Processor"))
local generateRef = require(ref("generateRef"))

local failures = 0

local function expect(condition: boolean, label: string)
	print(`  {if condition then "ok  " else "FAIL"}  {label}`)

	if not condition then
		failures += 1
	end
end

local function session()
	local game = Fakes.installGlobals()
	local server = Fakes.new("ServerScriptService", nil, game)
	local a = Fakes.new("ModuleScript", "A", server)
	a.Source = "v1"

	local tree = Tree.new()

	for _, instance in { game, server, a } do
		tree:insertInstance(instance, generateRef(), { keepUnknowns = false })
	end

	local processor = Processor.new(tree, {})
	processor.sources:scan()

	return {
		a = a,
		processor = processor,
		sources = processor.sources,
		--- Disk sends `text`; with `lands = false` Studio ignores the write
		disk = function(text: string, lands: boolean?)
			local write = Fakes.Dom.writeProperty

			if lands == false then
				Fakes.Dom.writeProperty = function()
					return true
				end
			end

			processor:applyChanges({
				additions = {},
				updates = { { id = tree:getId(a), properties = { Source = { String = text } } } },
				removals = {},
			})
			Fakes.Dom.writeProperty = write
		end,
		push = function()
			return processor.read:onEvent({ kind = "Change", instance = a, property = "Source" })
		end,
	}
end

print("scenario: an edit without an event")
do
	local s = session()
	s.a.Source = "teammate"

	expect(#s.sources:scan().edited == 0, "one sighting is not enough: it may still be moving")
	local drift = s.sources:scan()
	expect(#drift.edited == 1 and drift.edited[1] == s.a, "the second one reports it")
	expect(#s.push().updates == 1, "and it is pushed like any edit")
	expect(#s.sources:scan().edited == 0 and #s.sources:scan().edited == 0, "once")
end

print("scenario: typing")
do
	local s = session()
	local reported = 0

	for index = 1, 5 do
		s.a.Source = `typing {index}`
		reported += #s.sources:scan().edited
	end

	expect(reported == 0, "a text that keeps changing is left to its events")
end

print("scenario: a disk edit that lands")
do
	local s = session()
	s.disk("v2")

	expect(#s.push().updates == 0, "its echo is not pushed back")
	s.sources:scan()
	local drift = s.sources:scan()
	expect(#drift.edited == 0 and #drift.lost == 0, "and it is not drift")

	s.a.Source = "edited right after"
	expect(#s.push().updates == 1, "a real edit right after it is pushed")
end

print("scenario: a disk edit that does not land")
do
	local s = session()
	s.disk("v2", false)

	s.sources:scan()
	local drift = s.sources:scan()
	expect(#drift.edited == 0, "the old text is never pushed over the file")
	expect(#drift.lost == 1 and drift.lost[1].text == "v2", "the disk text is applied again")

	local lost, refused, edited = 0, 0, 0

	for _ = 1, 20 do
		drift = s.sources:scan()
		lost += #drift.lost
		refused += #drift.refused
		edited += #drift.edited
	end

	expect(lost == 2 and refused == 1 and edited == 0, `it gives up after three tries and says so once ({lost}, {refused})`)

	s.a.Source = "edited by hand"
	s.sources:scan()
	expect(#s.sources:scan().edited == 1, "an edit made after that still syncs")
end

print("scenario: quick edits to one file")
do
	local s = session()
	s.disk("v2", false)
	s.disk("v3", false)

	-- The first write lands late, after the file moved on
	s.a.Source = "v2"
	expect(#s.push().updates == 0, "the older text landing late is not an edit")
	s.a.Source = "v3"
	expect(#s.push().updates == 0, "nor is the newer one")
end

print("scenario: a push that fails")
do
	local s = session()
	s.a.Source = "edit"
	expect(#s.push().updates == 1, "pushed")
	s.sources:pushFailed(s.a)
	s.sources:scan()
	expect(#s.sources:scan().edited == 1, "comes up again")
end

print("scenario: line endings")
do
	local s = session()
	s.disk("a\r\nb")
	s.a.Source = "a\nb"
	s.sources:scan()
	expect(#s.sources:scan().edited == 0, "Studio folding CRLF is not an edit")
end

if failures > 0 then
	error(`{failures} checks failed`)
end
