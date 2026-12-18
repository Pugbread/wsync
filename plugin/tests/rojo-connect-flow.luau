-- The connection flow's Rojo rule (Discovery.Policy, require-free): a daemon
-- serving a team's Rojo repository is never connected on its own. A scan the
-- plugin started by itself (AutoConnect, AutoReconnect) stops at
-- "[ROJO IDENTIFIED]" with a Connect button; a click connects, and a scan the
-- user started by clicking Connect connects straight away.

local Policy = require(ref("DiscoveryPolicy"))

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

local ENV = { placeName = "BloxStrike Dev", autoDiscover = true, host = "localhost", port = 7978 }

do
	local list = Policy.candidates({ host = "127.0.0.1", port = Policy.PORT_MIN, autoDiscover = true })
	expect(list[1].host == "127.0.0.1" and list[2].host == "localhost", "blocked IP still gets hostname fallback")
	expect(Policy.probeIssue({ kind = "ConnectFail" }) == nil, "ordinary closed ports are silent")
	local issue = Policy.probeIssue({ message = "Permission denied: SECRET" })
	expect(issue ~= nil and not string.find(issue, "SECRET"), "permission hint omits raw error")
	local http = Policy.probeIssue({ statusCode = 403, message = "SECRET" })
	expect(http ~= nil and string.find(http, "403") ~= nil and not string.find(http, "SECRET"), "HTTP status only")
	local scanning = Policy.step(Policy.initialState(), { kind = "start" })
	local failed = Policy.step(scanning, { kind = "scan-none-no-broker", generation = scanning.generation, message = issue })
	expect(Policy.describe(failed, ENV).status == issue, "failure reaches retry card")
	local retry = Policy.step(failed, { kind = "retry" })
	expect(retry.message == nil, "retry clears old diagnostic")
end

local function found(state, rojo: boolean)
	return Policy.step(state, {
		kind = "scan-found",
		generation = state.generation,
		host = "127.0.0.1",
		port = 7983,
		project = "BloxStrike",
		rojo = rojo,
	})
end

print("rule: a Rojo daemon the plugin found by itself waits for a click")
do
	local scanning, effect = Policy.step(Policy.initialState(), { kind = "start", auto = true })
	expect(scanning.name == "scanning" and effect == "scan", "AutoConnect starts a scan")

	local ready, readyEffect = found(scanning, true)
	expect(ready.name == "rojo-ready", "it stops at rojo-ready")
	expect(readyEffect == nil, "nothing connects")

	local card = Policy.describe(ready, ENV)
	expect(card.tag == "[ROJO IDENTIFIED]", "the card says [ROJO IDENTIFIED]")
	expect(card.action == "Connect", "with a Connect button")

	local connecting, connectEffect = Policy.step(ready, { kind = "connect" })
	expect(connecting.name == "found" and connectEffect == "connect", "the click connects")
	expect(connecting.port == 7983 and connecting.project == "BloxStrike", "to the identified daemon")
	expect(Policy.describe(connecting, ENV).tag == "[ROJO IDENTIFIED]", "still tagged while connecting")

	local idle = Policy.step(ready, { kind = "cancel" })
	expect(idle.name == "idle", "it can be dismissed")
end

print("rule: clicking Connect is the decision")
do
	local scanning = Policy.step(Policy.initialState(), { kind = "start" })
	local state, effect = found(scanning, true)

	expect(state.name == "found" and effect == "connect", "a clicked scan connects to a Rojo daemon at once")
	expect(Policy.describe(state, ENV).tag == "[ROJO IDENTIFIED]", "tagged")

	local errored = { name = "error", generation = 5, message = "boom" }
	local retried = Policy.step(errored :: any, { kind = "retry" })
	local _, retryEffect = found(retried, true)
	expect(retryEffect == "connect", "Retry is a click too")
end

print("rule: WSync's own daemons are unchanged")
do
	local scanning = Policy.step(Policy.initialState(), { kind = "start", auto = true })
	local state, effect = found(scanning, false)

	expect(state.name == "found" and effect == "connect", "AutoConnect still connects a WSync daemon")
	expect(Policy.describe(state, ENV).tag == nil, "no tag")
end

print(`\n{checks - failures}/{checks} checks passed`)

if failures > 0 then
	error(`{failures} check(s) failed`)
end
