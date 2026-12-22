-- The real plugin picker and broker contract, without HTTP or an open place.
local Broker = require(ref("Broker"))
local Policy = require(ref("DiscoveryPolicy"))
local HttpError = require(ref("TransportError"))
local a, b = string.rep("a", 32), string.rep("b", 32)
local request = string.rep("d", 32)
local env = { placeName = "Example", autoDiscover = true, host = "localhost", port = 7978 }
local place = { gameId = 42, placeId = 88, placeName = env.placeName }
local first, second = { id = a, name = "Projects" }, { id = b, name = "Games" }

assert(Broker.folders({}) == nil, "legacy desktop has one implicit destination")
assert(#Broker.folders({ folders = "bad list" }) == 0)
local folders = Broker.folders({
	folders = { first, second, first, { id = "../Games", name = "Injected" }, { id = request, name = "\n" }, false },
})
assert(#folders == 2 and folders[1].id == a and folders[2].name == "Games")
assert(Broker.shapeInitRequest(request, place, "/tmp/any") == nil)
assert(Broker.shapeInitRequest(request, place, b, true) == nil)
assert(HttpError.fromResponse({ Body = "Folder removed", StatusCode = 409 }).statusCode == 409)

local function found(scan, list, known, unpublished)
	return Policy.step(scan, {
		kind = "scan-none-broker",
		generation = scan.generation,
		folders = list,
		known = known,
		unpublished = unpublished,
		broker = { port = 7968 },
	})
end

local scanning = Policy.step(Policy.initialState(), { kind = "start", auto = true })
local ready, effect = found(scanning, folders)
assert(ready.name == "create-ready" and ready.folderId == a and effect == nil)
assert(Policy.describe(ready, env).action == "Choose folder")
assert(Policy.step(ready, { kind = "confirm" }) == ready, "no create without review")
local picker, showEffect = Policy.step(ready, { kind = "create" })
assert(showEffect == nil and picker.name == "create-confirm" and Policy.describe(picker, env).back)

local function choose(state, id, generation)
	return Policy.step(state, { kind = "select-folder", folderId = id, generation = generation })
end
assert(choose(picker, request, picker.generation) == picker, "must choose a listed folder")
assert(choose(picker, b, picker.generation - 1) == picker, "reject stale clicks")
picker = choose(picker, b, picker.generation)
assert(picker.folderId == b)
local back = Policy.step(picker, { kind = "back" })
assert(back.folderId == b and back.name == "create-ready")
picker = Policy.step(back, { kind = "create" })
local refresh, scanEffect = Policy.step(picker, { kind = "refresh" })
assert(scanEffect == "scan" and refresh.name == "scanning")
assert(Policy.step(refresh, { kind = "scan-none-broker", generation = picker.generation }) == refresh)
local refreshed = found(refresh, folders)
assert(refreshed.name == "create-confirm" and refreshed.folderId == b and refreshed.generation ~= picker.generation)
assert(choose(refreshed, a, picker.generation) == refreshed)
local missing, missingEffect = found(refresh, { first })
assert(missing.folderId == nil and missingEffect == nil, "never silently change a destination")
assert(Policy.step(missing, { kind = "confirm" }) == missing)
local offline = Broker.folders({ folders = { { id = b, name = "Available", isDefault = false } } })
local unavailable = found(scanning, offline)
assert(unavailable.folderId == nil and not offline[1].isDefault)
local noDefault = Policy.step(unavailable, { kind = "create" })
assert(Policy.step(noDefault, { kind = "confirm" }) == noDefault)
assert(choose(noDefault, b, noDefault.generation).folderId == b)
local creating, createEffect = Policy.step(refreshed, { kind = "confirm" })
assert(createEffect == "create" and creating.folderId == b)
assert(Policy.step(creating, { kind = "confirm" }) == creating, "ignore a second submission")
local body = Broker.shapeInitRequest(request, place, creating.folderId, creating.known)
assert(body.folderId == b and body.existingOnly == nil and body.path == nil and body.projectFolder == nil)
local failed =
	Policy.step(creating, { kind = "create-error", generation = creating.generation, message = "Folder changed" })
assert(Policy.describe(failed, env).action == "Refresh")
local retry = Policy.step(failed, { kind = "refresh" })
assert(retry.name == "scanning" and retry.generation ~= creating.generation)
local oneWay = Policy.step(retry, { kind = "scan-found", generation = retry.generation, rojo = true, project = "Repo" })
assert(oneWay.name == "rojo-ready", "refresh should never grant a one-way sync")
local waiting = Policy.step(creating, { kind = "create-ok", generation = creating.generation })
waiting = Policy.step(waiting, { kind = "wait-progress", generation = waiting.generation, attempt = 1, total = 15 })
local cancelled = Policy.step(waiting, { kind = "cancel" })
assert(cancelled.known and cancelled.folderId == nil, "cancelling a wait cannot create a duplicate")

local known = found(refresh, folders, true)
assert(known.name == "create-ready" and known.known and known.folders == nil and known.folderId == nil)
assert(Policy.describe(known, env).action == "Open project")
local reopen, openEffect = Policy.step(known, { kind = "create" })
assert(openEffect == "create" and reopen.known)
local reopenBody = Broker.shapeInitRequest(request, place, reopen.folderId, reopen.known)
assert(reopenBody.existingOnly and reopenBody.folderId == nil)
assert(found(scanning, {}).name == "error")
assert(found(scanning, folders, false, true).name == "error")
local legacy = found(scanning, nil)
local legacyReview = Policy.step(legacy, { kind = "create" })
local legacyCreate, legacyEffect = Policy.step(legacyReview, { kind = "confirm" })
assert(legacyEffect == "create" and legacyCreate.folderId == nil)
assert(Broker.shapeInitRequest(request, place).folderId == nil)
print("Project folders: destination choice, refresh, legacy and reopen passed")
