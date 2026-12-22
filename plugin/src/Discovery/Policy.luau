--!strict
-- Pure connection-flow policy (Design §9.2/§9.4 as amended; user-ruled
-- Ro-Sync model): portless auto-discovery is the only primary flow, and the
-- Not Connected page is a status card driven by a small state machine.
--
-- This module owns every decision that does not need a socket or a Roblox
-- API:
--
--   * candidate ordering  — the Settings `Host:Port` override first, then
--                           `localhost:7978-7990` (deduplicated); with
--                           `AutoDiscover = false` the Settings candidate is
--                           the whole list (pure manual mode)
--   * matching            — strict-GameId ranking of `/hello` responses
--                           against the open place
--   * the state machine   — idle → scanning → found/rojo-ready/create-ready/no-broker,
--                           the two-step Create Project confirm (Confirm is
--                           the only transition that emits a create request),
--                           bounded daemon wait, retry/cancel with a
--                           generation counter that aborts stale async work
--   * presentation        — the status line, dot color and action button for
--                           every state (Design §9.2 vocabulary)
--
-- A daemon serving a team's Rojo repository (hello `scope: "rojo"`) is never
-- connected on its own: a scan the plugin started by itself (AutoConnect on
-- place open, AutoReconnect) stops at `rojo-ready` — "[ROJO IDENTIFIED]" and a
-- Connect button — and only a click connects. A scan the user started by
-- clicking Connect connects straight away; that click was the decision.
--
-- Discovery orchestrates the HTTP side; App executes the effects this
-- machine returns. No requires, no Roblox APIs — loadable under a standalone
-- `luau` binary for behavior tests (the Broker/WriteRules pattern).

local Policy = {}

Policy.LOCAL_HOST = "localhost"
Policy.PORT_MIN = 7978
Policy.PORT_MAX = 7990

-- Match ranks, higher wins; the scan may stop early at MATCH_EXACT.
Policy.MATCH_NONE = 0
Policy.MATCH_WEAK = 1 -- claimless daemon for an unpublished place, or a placeIds claim that excludes this place
Policy.MATCH_GAME = 2 -- gameId matches, no placeIds claim
Policy.MATCH_EXACT = 3 -- gameId and placeId both match

export type Candidate = {
	host: string,
	port: number,
	https: boolean,
}

export type Settings = {
	host: string,
	port: number,
	https: boolean?,
	autoDiscover: boolean,
}

export type PlaceIdentity = {
	gameId: number,
	placeId: number,
}

export type HelloClaim = {
	gameId: number?,
	placeIds: { number }?,
	[string]: any,
}

--- Studio can reject numeric loopback addresses even when localhost works.
--- Keep saved local overrides, discovery, and subsequent requests on one name.
function Policy.connectionHost(host: string): string
	local hostname = string.lower(host)
	if
		hostname == "localhost"
		or hostname == "127.0.0.1"
		or hostname == "0.0.0.0"
		or hostname == "::1"
		or hostname == "[::1]"
	then
		return Policy.LOCAL_HOST
	end
	return host
end

--- The ordered `/hello` probe list: the Settings `Host:Port` override first
--- (it participates in discovery, so pointing it at a remote daemon needs no
--- extra UI), then the local range — minus the Settings address when it
--- already falls inside it. `autoDiscover = false` restricts the scan to the
--- Settings candidate alone.
function Policy.candidates(settings: Settings): { Candidate }
	local host = Policy.connectionHost(settings.host)
	local list: { Candidate } = {
		{
			host = host,
			port = settings.port,
			https = settings.https == true,
		},
	}

	if not settings.autoDiscover then
		return list
	end

	local coveredPort = if host == Policy.LOCAL_HOST then settings.port else nil

	for port = Policy.PORT_MIN, Policy.PORT_MAX do
		if port ~= coveredPort then
			table.insert(list, {
				host = Policy.LOCAL_HOST,
				port = port,
				https = false,
			})
		end
	end

	return list
end

--- Rank a daemon's `/hello` claim against the open place (strict GameId):
--- for a published place only daemons claiming our GameId qualify — a
--- claimless daemon never matches — with `placeIds` refining among them; an
--- unpublished place takes the first claimless daemon.
function Policy.rankHello(hello: HelloClaim, place: PlaceIdentity): number
	if place.gameId ~= 0 then
		if hello.gameId ~= place.gameId then
			return Policy.MATCH_NONE
		end

		local placeIds = hello.placeIds

		if placeIds and #placeIds > 0 then
			return if table.find(placeIds, place.placeId) then Policy.MATCH_EXACT else Policy.MATCH_WEAK
		end

		return Policy.MATCH_GAME
	else
		if not hello.gameId or hello.gameId == 0 then
			return Policy.MATCH_WEAK
		end

		return Policy.MATCH_NONE
	end
end

--------------------------------------------------------------------------------
-- Connection state machine
--------------------------------------------------------------------------------

export type StateName =
	"idle"
	| "scanning"
	| "found"
	| "rojo-ready"
	| "create-ready"
	| "create-confirm"
	| "creating"
	| "waiting-daemon"
	| "no-broker"
	| "error"

export type Folder = { id: string, name: string, isDefault: boolean? }

export type State = {
	name: StateName,
	--- Bumped by every user-initiated transition; async completions carry the
	--- generation they started under and are ignored when it went stale
	generation: number,
	-- scanning: the user clicked Connect (a Rojo daemon found by this scan
	-- connects); false for AutoConnect/AutoReconnect scans
	manual: boolean?,
	refreshPicker: boolean?,
	-- found / rojo-ready: the daemon to connect to
	host: string?,
	port: number?,
	project: string?,
	-- found / rojo-ready: the daemon serves a team's Rojo repository
	rojo: boolean?,
	-- create flow: the broker match the request goes to (opaque to the machine)
	broker: any?,
	-- create flow: the broker already has a project for this game (its hello
	-- `games` list names the open place's GameId), so the POST adopts and
	-- serves it instead of creating anything — no confirm ceremony needed
	known: boolean?,
	folders: { Folder }?,
	folderId: string?,
	-- waiting-daemon: bounded re-scan progress
	attempt: number?,
	total: number?,
	-- error: what went wrong
	message: string?,
}

export type EventKind =
	-- User intents
	"start" -- idle: the action button (`auto` unset) or AutoConnect/AutoReconnect (`auto = true`)
	| "connect" -- rojo-ready: the user's click that connects to the identified Rojo daemon
	| "cancel" -- scanning/found → idle; waiting-daemon → create-ready
	| "retry" -- no-broker/error: back to a fresh scan
	| "create" -- create-ready: confirm step for a new project; straight to the POST for a known one
	| "select-folder"
	| "refresh"
	| "confirm" -- create-confirm: POST the request (step 2 — the only NEW-project emitter)
	| "back" -- create-confirm: return to create-ready (Escape does the same)
	| "reset" -- any: App dropped the flow (disconnect)
	-- Async completions (require a matching generation)
	| "scan-found"
	| "scan-none-broker"
	| "scan-none-no-broker"
	| "create-ok"
	| "create-error"
	| "wait-progress"
	| "wait-found"
	| "wait-exhausted"

export type Event = {
	kind: EventKind,
	generation: number?,
	auto: boolean?,
	rojo: boolean?,
	host: string?,
	port: number?,
	project: string?,
	broker: any?,
	known: boolean?,
	unpublished: boolean?,
	folders: { Folder }?,
	folderId: string?,
	attempt: number?,
	total: number?,
	message: string?,
}

--- What App must do after a transition: run the candidate scan, hand the
--- resolved address to Core, POST `/projects/init`, or start the bounded
--- daemon wait.
export type Effect = "scan" | "connect" | "create" | "wait"

local WAIT_EXHAUSTED_MESSAGE = "The project is ready, but the connection timed out. Check the WSync app and refresh."
local CREATE_FAILED_MESSAGE = "WSync could not start this project. Check the desktop app and refresh."

function Policy.initialState(): State
	return {
		name = "idle",
		generation = 0,
	}
end

local function make(name: StateName, generation: number, extra: { [string]: any }?): State
	local state: { [string]: any } = {
		name = name,
		generation = generation,
	}

	if extra then
		for key, value in extra do
			state[key] = value
		end
	end

	return (state :: any) :: State
end

--- Advance the machine. Returns the next state plus the effect App must run.
--- An event that does not apply — wrong source state, or an async completion
--- whose generation went stale — returns the *same* state table (identity)
--- and no effect, so callers can cheaply skip no-op updates.
function Policy.step(state: State, event: Event): (State, Effect?)
	local kind = event.kind

	-- User intents ----------------------------------------------------------

	if kind == "start" then
		if state.name == "idle" then
			return make("scanning", state.generation + 1, { manual = event.auto ~= true }), "scan"
		end
	elseif kind == "connect" then
		if state.name == "rojo-ready" then
			return make("found", state.generation + 1, {
				host = state.host,
				port = state.port,
				project = state.project,
				rojo = true,
			}),
				"connect"
		end
	elseif kind == "cancel" then
		if state.name == "scanning" or state.name == "found" or state.name == "rojo-ready" then
			return make("idle", state.generation + 1), nil
		elseif state.name == "waiting-daemon" then
			return make("create-ready", state.generation + 1, { broker = state.broker, known = true }), nil
		end
	elseif kind == "retry" then
		if state.name == "no-broker" or state.name == "error" then
			return make("scanning", state.generation + 1, { manual = true }), "scan"
		end
	elseif kind == "refresh" then
		-- Refresh checks the list without granting a one-way Rojo sync.
		if
			state.name == "create-ready"
			or state.name == "create-confirm"
			or state.name == "error"
			or state.name == "no-broker"
		then
			return make("scanning", state.generation + 1, {
				manual = false,
				folderId = state.folderId,
				refreshPicker = state.name == "create-confirm",
			}),
				"scan"
		end
	elseif kind == "select-folder" then
		if state.name == "create-confirm" and state.folders and event.generation == state.generation then
			for _, folder in state.folders do
				if folder.id == event.folderId then
					local selected = table.clone(state)
					selected.folderId = folder.id
					return selected, nil
				end
			end
		end
	elseif kind == "create" then
		if state.name == "create-ready" then
			-- A known game skips the confirm ceremony: the POST is an
			-- idempotent adopt-and-serve of the project the broker already
			-- has, not a creation (the broker's existing-gameId rule)
			if state.known then
				return make("creating", state.generation + 1, { broker = state.broker, known = true }), "create"
			end

			return make("create-confirm", state.generation, {
				broker = state.broker,
				folders = state.folders,
				folderId = state.folderId,
			}),
				nil
		end
	elseif kind == "confirm" then
		if state.name == "create-confirm" then
			-- The one and only transition that emits a NEW-project request
			if state.folders ~= nil and not state.folderId then
				return state, nil
			end
			return make("creating", state.generation + 1, { broker = state.broker, folderId = state.folderId }),
				"create"
		end
	elseif kind == "back" then
		if state.name == "create-confirm" then
			return make("create-ready", state.generation, {
				broker = state.broker,
				folders = state.folders,
				folderId = state.folderId,
			}),
				nil
		end
	elseif kind == "reset" then
		return make("idle", state.generation + 1), nil
	else
		-- Async completions -------------------------------------------------

		if event.generation ~= state.generation then
			return state, nil
		end

		if kind == "scan-found" then
			if state.name == "scanning" then
				-- A Rojo daemon the plugin found by itself waits for a click
				if event.rojo and not state.manual then
					return make("rojo-ready", state.generation, {
						host = event.host,
						port = event.port,
						project = event.project,
						rojo = true,
					}),
						nil
				end

				return make("found", state.generation, {
					host = event.host,
					port = event.port,
					project = event.project,
					rojo = event.rojo == true,
				}),
					"connect"
			end
		elseif kind == "scan-none-broker" then
			if state.name == "scanning" then
				if event.unpublished then
					return make("error", state.generation, {
						message = "Publish this place to Roblox before creating a project, then refresh.",
					}),
						nil
				end
				local folders = if event.known then nil else event.folders
				local folderId: string? = nil
				if folders then
					if #folders == 0 then
						return make("error", state.generation, {
							message = "No project folder is available. Add one in WSync Settings, then refresh.",
						}),
							nil
					end
					-- A refresh must not replace a vanished selection silently.
					if not state.folderId and folders[1].isDefault ~= false then
						folderId = folders[1].id
					end
					for _, folder in folders do
						if folder.id == state.folderId then
							folderId = folder.id
							break
						end
					end
				end
				return make(
					if state.refreshPicker and not event.known then "create-confirm" else "create-ready",
					state.generation,
					{
						broker = event.broker,
						known = event.known == true,
						folders = folders,
						folderId = folderId,
					}
				),
					nil
			end
		elseif kind == "scan-none-no-broker" then
			if state.name == "scanning" then
				return make("no-broker", state.generation, { message = event.message }), nil
			end
		elseif kind == "create-ok" then
			if state.name == "creating" then
				return make("waiting-daemon", state.generation, { broker = state.broker, known = true }), "wait"
			end
		elseif kind == "create-error" then
			if state.name == "creating" then
				return make("error", state.generation, {
					message = event.message or CREATE_FAILED_MESSAGE,
				}),
					nil
			end
		elseif kind == "wait-progress" then
			if state.name == "waiting-daemon" then
				return make("waiting-daemon", state.generation, {
					broker = state.broker,
					known = true,
					attempt = event.attempt,
					total = event.total,
				}),
					nil
			end
		elseif kind == "wait-found" then
			if state.name == "waiting-daemon" then
				return make("found", state.generation, {
					host = event.host,
					port = event.port,
					project = event.project,
				}),
					"connect"
			end
		elseif kind == "wait-exhausted" then
			if state.name == "waiting-daemon" then
				return make("error", state.generation, { message = WAIT_EXHAUSTED_MESSAGE }), nil
			end
		end
	end

	return state, nil
end

--------------------------------------------------------------------------------
-- Presentation
--------------------------------------------------------------------------------

export type Dot = "neutral" | "green" | "accent" | "amber" | "red"

export type Env = {
	placeName: string,
	autoDiscover: boolean,
	host: string,
	port: number,
}

export type Descriptor = {
	label: string,
	status: string,
	dot: Dot,
	action: string?,
	back: boolean,
	tag: string?,
}

Policy.ROJO_TAG = "[ROJO IDENTIFIED]"

local function describe(
	label: string,
	text: string,
	dot: Dot,
	action: string?,
	back: boolean?,
	rojo: boolean?
): Descriptor
	return {
		label = label,
		status = text,
		dot = dot,
		action = action,
		back = back == true,
		tag = if rojo then Policy.ROJO_TAG else nil,
	}
end

function Policy.describe(state: State, env: Env): Descriptor
	local name = state.name

	if name == "idle" then
		return describe(
			"Disconnected",
			if env.autoDiscover
				then "Find a project for this place or set up a new sync."
				else "Connect to " .. env.host .. ":" .. tostring(env.port) .. ".",
			"neutral",
			"Connect"
		)
	elseif name == "scanning" then
		return describe(
			"Searching",
			if env.autoDiscover
				then "Looking for this place in your WSync projects…"
				else "Checking " .. env.host .. ":" .. tostring(env.port) .. "…",
			"accent",
			"Cancel"
		)
	elseif name == "found" then
		return describe(
			"Connecting",
			"Opening " .. (state.project or "your project") .. "…",
			"green",
			"Cancel",
			false,
			state.rojo
		)
	elseif name == "rojo-ready" then
		return describe(
			"Rojo · One-way sync",
			"Connecting replaces this place’s scripts with files from "
				.. (state.project or "the repository")
				.. ". Edits only sync from disk to Studio.",
			"amber",
			"Connect",
			false,
			true
		)
	elseif name == "create-ready" then
		if state.known then
			return describe(
				"Existing project",
				"This place already has a project. Reconnect to the same files.",
				"accent",
				"Open project"
			)
		end
		if state.folders then
			return describe(
				"New sync",
				"Choose where to create the local project for this place.",
				"accent",
				"Choose folder"
			)
		end
		return describe("New sync", "Set up a local project for this place.", "accent", "Set up sync")
	elseif name == "create-confirm" then
		return describe(
			"New sync",
			if state.folders and not state.folderId
				then "Select an available folder to continue."
				elseif state.folders then "WSync creates a subfolder for this place."
				else "Create a project in the default folder set in the WSync desktop app?",
			"accent",
			"Create & sync",
			true
		)
	elseif name == "creating" then
		return describe(
			"Starting sync",
			if state.known then "Opening your project…" else "Creating your local project…",
			"accent",
			nil
		)
	elseif name == "waiting-daemon" then
		return describe(
			"Starting sync",
			if state.attempt
				then "Waiting for the project to connect… (" .. tostring(state.attempt) .. "/" .. tostring(
					state.total
				) .. ")"
				else "Waiting for the project to connect…",
			"accent",
			"Cancel"
		)
	elseif name == "no-broker" then
		return describe(
			"Can’t reach WSync",
			state.message or "Check that the desktop app is open and has a project folder in Settings. Then refresh.",
			"amber",
			"Refresh"
		)
	end

	return describe("Sync unavailable", state.message or "Check the WSync desktop app and refresh.", "red", "Refresh")
end

return Policy
