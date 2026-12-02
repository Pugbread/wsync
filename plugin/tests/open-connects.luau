-- Opening a place that a project lists starts its daemon without a click; a new
-- game, or a place nobody set up, still waits for one. The real state machine;
-- `ref` and `require` arrive from harness/loader.luau.

local Policy = require(ref("Policy"))

local failures = 0

local function expect(condition: boolean, label: string)
	print(`  {if condition then "ok  " else "FAIL"}  {label}`)

	if not condition then
		failures += 1
	end
end

--- Place opened, no daemon answering, the app answering with `event`
local function open(event)
	local scanning = Policy.step(Policy.initialState(), { kind = "start" })
	event.generation = scanning.generation

	return Policy.step(scanning, event)
end

local broker = {}

local state, effect = open({ kind = "scan-none-broker", broker = broker, known = true, listed = true })
expect(state.name == "creating" and effect == "create" and state.broker == broker, "a listed place is served at once")

state, effect = Policy.step(state, { kind = "create-ok", generation = state.generation })
expect(state.name == "waiting-daemon" and effect == "wait", "then its daemon is waited for")

local canceled, after = Policy.step(state, { kind = "cancel" })
expect(canceled.name == "create-ready" and after == nil, "cancelling leaves the button, it does not start over")

state, effect = open({ kind = "scan-none-broker", broker = broker, known = true, listed = false })
expect(state.name == "create-ready" and effect == nil, "an unlisted place of a known game waits for a click")

state, effect = open({ kind = "scan-none-broker", broker = broker, known = false, listed = false })
expect(state.name == "create-ready" and effect == nil, "a new game waits for a click")

state, effect = open({ kind = "scan-none-no-broker" })
expect(state.name == "no-broker" and effect == "watch", "without the app, the place keeps looking for it")

state, effect = Policy.step(state, { kind = "retry" })
expect(state.name == "scanning" and effect == "scan", "and starts over when it appears")

if failures > 0 then
	error(`{failures} checks failed`)
end
