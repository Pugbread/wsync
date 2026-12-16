--!strict
-- Bulk-transfer ops for the daemon-driven "Keep Studio" pull (Design §7.4-A;
-- pinned wave-4 contracts): `read_subtree` snapshots a live Studio subtree
-- in the AddedSnapshot wire shape with every script `Source` elided into a
-- SHA-256 manifest, and `source_read` streams the exact captured bytes in
-- bounded base64 parts (offset + total, eof-terminated) so the daemon can
-- verify each script against the manifest.
--
-- Stability contract (pinned): the bytes served by `source_read` are the
-- bytes captured by `read_subtree` (editor-aware, ScriptEditorService first)
-- — cached per ref in Remote/SourceCache with a sliding 60 s TTL and
-- transfer-scoped completion invalidation, so a mid-transfer editor
-- keystroke can never tear a stream. A cache miss re-captures from the live
-- instance; the daemon's SHA-256 check catches any drift and restarts that
-- entry's transfer with a fresh `read_subtree`.
--
-- Refs: tracked instances use their tree refs; untracked descendants (and
-- pending Studio-only divergence entries) get plugin-minted refs held in a
-- transfer-local registry — never inserted into the live tree, so transfer
-- handles cannot leak into live syncback. Core wires the tree and the
-- divergence side registry in through `Bulk.attach` for the session's
-- lifetime; without a session both ops answer CONFLICT.

local ScriptEditorService = game:GetService("ScriptEditorService")

local WSync = script:FindFirstAncestor("WSync")

local Log = require(WSync.Log)
local SyncScope = require(WSync.SyncScope)
local SourceHash = require(WSync.Remote.SourceHash)
local Base64 = require(WSync.Lib.Base64)
local Hex = require(WSync.Transport.Hex)
local generateRef = require(WSync.Helpers.generateRef)

local Error = require(script.Parent.Parent.Error)
local SourceCache = require(script.Parent.Parent.SourceCache)

type Args = { [string]: any }

export type Session = {
	getInstanceForRef: (ref: buffer) -> Instance?,
	getRefForInstance: (instance: Instance) -> buffer?,
	resolvePendingRemoval: (refHex: string) -> Instance?,
	pendingRefForInstance: (instance: Instance) -> string?,
	-- The read-processor snapshotting pair (Core/Processor/Read), injected so
	-- this module reuses the exact live-sync property semantics without a
	-- Remote -> Core require
	snapshotProperties: (instance: Instance, skipProperties: { [string]: boolean }?) -> { [string]: any },
	shouldSyncProperties: (instance: Instance) -> boolean,
	-- The exclusion rule (SyncScope: `AvoidSync` / `--!ignoresync`),
	-- injected for the same reason
	isExcluded: (instance: Instance) -> (boolean, string?),
}

local Bulk = {}

Bulk.LIMITS = {
	sourceReadMaxLen = 65536,
	sourceReadMaxParts = 64,
	sourceReadBatchBytes = 256 * 1024,
	subtreeMaxNodes = 20000,
	sourceTtlSeconds = SourceCache.TTL_SECONDS,
}

local SKIP_SOURCE: { [string]: boolean } = { Source = true }

local session: Session? = nil
local epoch = 0
local cache = SourceCache.new()

-- Transfer-local minted refs for untracked instances, stable across repeated
-- reads (sliding TTL, swept together with the source cache)
local mintedInstances: { [string]: Instance } = {}
local mintedRefs: { [Instance]: string } = {}
local mintedTouched: { [string]: number } = {}
local oldestMint = math.huge

--------------------------------------------------------------------------------
-- Session + registry lifecycle
--------------------------------------------------------------------------------

local function clearTransferState()
	epoch += 1
	SourceCache.clear(cache)
	SourceHash.clear()
	oldestMint = math.huge
	table.clear(mintedInstances)
	table.clear(mintedRefs)
	table.clear(mintedTouched)
end

--- Also changes when the transport drops before Core detaches. A paged
--- verify is only valid on the connection that requested its first page.
function Bulk.transferEpoch(): number
	return epoch
end

--- Core wires the active session in after the processor hydrates.
function Bulk.attach(newSession: Session)
	session = newSession
	clearTransferState()
end

--- The attached session, or nil between sessions (the verify ops in
--- Handlers/Sync resolve refs through the same bridge).
function Bulk.activeSession(): Session?
	return session
end

--- Core detaches on stop; a torn-down session invalidates every transfer.
function Bulk.detach()
	session = nil
	clearTransferState()
end

--- Transport hook (Remote.onTransportDisconnect): a transfer cannot outlive
--- the socket that drives it — the daemon restarts from `read_subtree`.
function Bulk.onTransportDisconnect()
	clearTransferState()
end

local function sweepMinted(now: number)
	if now - oldestMint <= SourceCache.TTL_SECONDS then
		return
	end

	oldestMint = math.huge
	for refHex, touched in mintedTouched do
		if now - touched > SourceCache.TTL_SECONDS then
			local instance = mintedInstances[refHex]

			if instance then
				mintedRefs[instance] = nil
			end

			mintedInstances[refHex] = nil
			mintedTouched[refHex] = nil
		else
			oldestMint = math.min(oldestMint, touched)
		end
	end
end

local function requireSession(): Session
	if session == nil then
		error(Error.new(Error.CONFLICT, "no active sync session — connect the plugin before bulk transfers"), 0)
	end

	return session :: Session
end

--------------------------------------------------------------------------------
-- Ref resolution
--------------------------------------------------------------------------------

local function validateRefArg(value: any): (string, buffer)
	local decoded = Hex.decode(value)

	if decoded == nil then
		error(Error.new(Error.INVALID_ARGUMENT, "ref must be a 32-char hex string"), 0)
	end

	return (value :: string):lower(), decoded
end

--- Resolve a wire ref to a live instance: the tree first, then the pending
--- divergence removals (Studio-only entries named by plugin-minted refs),
--- then the transfer-local minted registry.
local function resolveRef(activeSession: Session, refHex: string, ref: buffer, now: number): Instance?
	local tracked = activeSession.getInstanceForRef(ref)

	if tracked ~= nil then
		return tracked
	end

	local pending = activeSession.resolvePendingRemoval(refHex)

	if pending ~= nil then
		return pending
	end

	local minted = mintedInstances[refHex]

	if minted then
		mintedTouched[refHex] = now
		return minted
	end

	return nil
end

--- The wire ref hex for an instance inside a subtree walk: the tree ref when
--- tracked, then the ref the divergence upload already minted for it, then a
--- transfer-local minted ref (registry-stable across repeated reads).
local function refHexFor(activeSession: Session, instance: Instance, now: number): string
	local tracked = activeSession.getRefForInstance(instance)

	if tracked ~= nil then
		return Hex.encode(tracked)
	end

	local pending = activeSession.pendingRefForInstance(instance)

	if pending ~= nil then
		return pending
	end

	local existing = mintedRefs[instance]

	if existing ~= nil then
		mintedTouched[existing] = now
		return existing
	end

	local refHex = Hex.encode(generateRef())

	mintedInstances[refHex] = instance
	mintedRefs[instance] = refHex
	mintedTouched[refHex] = now
	oldestMint = math.min(oldestMint, now)

	return refHex
end

--------------------------------------------------------------------------------
-- Source capture (editor-aware, cache-backed)
--------------------------------------------------------------------------------

--- Read a script's source through ScriptEditorService so an open editor
--- draft is reflected (the Inspect/Write convention); falls back to the raw
--- property.
local function readScriptSource(instance: Instance): string
	local ok, source = pcall(function()
		return ScriptEditorService:GetEditorSource(instance :: any)
	end)

	if ok and type(source) == "string" then
		return source
	end

	return (instance :: any).Source
end

--- Capture a script's current source into the cache: these exact bytes (and
--- their SHA-256) are what the manifest reports and `source_read` serves.
local function captureSource(
	instance: Instance,
	refHex: string,
	now: number,
	inspectedSource: string?
): SourceCache.Entry
	local source = inspectedSource
	if source == nil then
		local ok, current = pcall(readScriptSource, instance)
		if not ok or type(current) ~= "string" then
			error(Error.new(Error.PLUGIN_ERROR, `failed to read the source of '{instance.Name}'`), 0)
		end
		source = current
	end

	return SourceCache.capture(cache, refHex, source, SourceHash.hex(instance, source), now)
end

--------------------------------------------------------------------------------
-- Subtree snapshotting (read-processor conventions, Source elided)
--------------------------------------------------------------------------------

type WalkState = {
	session: Session,
	now: number,
	nodes: number,
	sourceCount: number,
	codeScope: boolean,
	sources: { [string]: { bytes: number, sha256: string } },
}

local function buildPod(instance: Instance, state: WalkState, forcedRefHex: string?): { [string]: any }?
	if forcedRefHex == nil and state.codeScope and not SyncScope.isCodeClass(instance.ClassName) then
		-- Code scope (Design §7.0, pinned): subtree results carry only the
		-- four allowlisted classes as children — the daemon relies on this
		-- for the Studio → disk pull. Folders pass even when scriptless. The
		-- explicitly requested root always answers (the daemon chose its
		-- ref); the sources map is unaffected either way.
		return nil
	end

	local inspectedSource: string? = nil
	if forcedRefHex == nil then
		-- The marker check and the manifest must describe the same text.
		local excluded, source = state.session.isExcluded(instance)
		if excluded then
			return nil
		end
		inspectedSource = source
	end

	state.nodes += 1

	if state.nodes > Bulk.LIMITS.subtreeMaxNodes then
		error(
			Error.new(
				Error.INVALID_ARGUMENT,
				`subtree exceeds {Bulk.LIMITS.subtreeMaxNodes} instances — page by reading child refs instead`
			),
			0
		)
	end

	-- The root keeps the exact ref the daemon asked for (it may have resolved
	-- through the pending-divergence registry), so the manifest keys, the pod
	-- id and later source_read calls all line up
	local refHex = forcedRefHex or refHexFor(state.session, instance, state.now)
	local isScript = instance:IsA("LuaSourceContainer")

	-- Snapshot everything, then keep exactly what the per-property rule lets
	-- sync: scripts carry their full property set (sans Source, manifested
	-- separately), and every in-scope instance carries Attributes and Tags —
	-- stripping those here while the connect diff counts them is what made a
	-- review row reappear at every reconnect
	local properties = state.session.snapshotProperties(instance, if isScript then SKIP_SOURCE else nil)

	for property in pairs(properties) do
		if not state.session.shouldSyncProperties(instance, property) then
			properties[property] = nil
		end
	end

	if isScript then
		local entry = captureSource(instance, refHex, state.now, inspectedSource)

		state.sourceCount += 1
		state.sources[refHex] = {
			bytes = #entry.bytes,
			sha256 = entry.sha256,
		}
	end

	if next(properties) == nil then
		-- The ArgonEmpty marker keeps an empty property map an object through
		-- JSONEncode (Core/Snapshot.validateProperties, wire contract)
		properties.ArgonEmpty = { Bool = true }
	end

	local children = {}

	for _, child in instance:GetChildren() do
		local pod = buildPod(child, state)

		if pod ~= nil then
			table.insert(children, pod)
		end
	end

	return {
		id = refHex,
		meta = { keepUnknowns = false },
		name = instance.Name,
		class = instance.ClassName,
		properties = properties,
		children = children,
	}
end

--------------------------------------------------------------------------------
-- Ops
--------------------------------------------------------------------------------

Bulk.ops = {} :: { [string]: (args: Args, ctx: any) -> any }

--- `read_subtree {ref}` → `{snapshot}`: the AddedSnapshot-shaped subtree
--- read live from Studio. Every script `Source` is elided; the root carries
--- a `sources` map `{"<ref-hex>": {bytes, sha256}}` covering the subtree,
--- and the captured bytes are pinned in the source cache for `source_read`.
function Bulk.ops.read_subtree(args: Args, _ctx)
	local activeSession = requireSession()
	local refHex, ref = validateRefArg(args.ref)
	local now = os.clock()

	sweepMinted(now)

	local instance = resolveRef(activeSession, refHex, ref, now)

	if instance == nil then
		error(Error.new(Error.NOT_FOUND, `no instance for ref {refHex}`), 0)
	end

	local state: WalkState = {
		session = activeSession,
		now = now,
		nodes = 0,
		sourceCount = 0,
		-- Rojo scope pulls what its files can carry, like code scope
		codeScope = SyncScope.isCode() or SyncScope.isRojo(),
		sources = {},
	}

	local pod = buildPod(instance, state, refHex)

	if pod == nil then
		-- Unreachable (the requested root always answers); kept for typing
		-- and as a tripwire
		error(Error.new(Error.NOT_FOUND, `no instance for ref {refHex}`), 0)
	end

	local okParent, parentInstance = pcall(function()
		return instance.Parent
	end)

	if okParent and parentInstance ~= nil then
		local parentRef = activeSession.getRefForInstance(parentInstance)

		if parentRef ~= nil then
			pod.parent = Hex.encode(parentRef)
		end
	end

	-- Omitted when the subtree holds no scripts: an empty Luau map would
	-- JSON-encode as an array
	local sourceCount = state.sourceCount

	if sourceCount > 0 then
		pod.sources = state.sources
	end

	Log.trace(`read_subtree: {state.nodes} nodes, {sourceCount} script sources`)

	return { snapshot = pod, sourceReadBatch = 1 }
end

local function readPart(
	activeSession: Session,
	refHex: string,
	ref: buffer,
	offset: number,
	maxLen: number,
	now: number
)
	local cached = SourceCache.read(cache, refHex, offset, maxLen, now)

	if cached == nil then
		-- Cache miss (expired, completed, or never captured): re-capture from
		-- the live instance — the daemon's SHA-256 check owns drift detection
		local instance = resolveRef(activeSession, refHex, ref, now)

		if instance == nil then
			error(Error.new(Error.NOT_FOUND, `no instance for ref {refHex}`), 0)
		end

		if not instance:IsA("LuaSourceContainer") then
			error(Error.new(Error.INVALID_ARGUMENT, `ref {refHex} is not a script`), 0)
		end

		captureSource(instance, refHex, now)

		cached = SourceCache.read(cache, refHex, offset, maxLen, now)
	end

	local part = cached :: SourceCache.ReadResult

	return {
		data = Base64.encode(part.data),
		eof = part.eof,
		totalBytes = part.totalBytes,
	}
end

-- Multiple complete scripts can share one request. Check the entire envelope
-- before consuming a capture, and bound both the work and the encoded reply.
local function readBatch(activeSession: Session, entries: any, now: number)
	local function invalid(message: string)
		error(Error.new(Error.INVALID_ARGUMENT, message), 0)
	end

	if type(entries) ~= "table" or #entries < 1 or #entries > Bulk.LIMITS.sourceReadMaxParts then
		invalid("entries must be an array of 1-64 parts")
	end

	local seen: { [string]: boolean } = {}
	local requests = table.create(#entries)
	local bytes = 0
	local count = 0
	for index, entry in entries do
		if type(index) ~= "number" or index % 1 ~= 0 or index < 1 or index > #entries or type(entry) ~= "table" then
			invalid("entries must be an array of parts")
		end
		local refHex, ref = validateRefArg(entry.ref)
		local maxLen = entry.maxLen
		if seen[refHex] or entry.offset ~= nil then
			invalid("batched reads need distinct refs at the start of each script")
		end
		if type(maxLen) ~= "number" or maxLen % 1 ~= 0 or maxLen < 1 or maxLen > Bulk.LIMITS.sourceReadMaxLen then
			invalid("each maxLen must be an integer of 1-65536")
		end
		bytes += maxLen
		if bytes > Bulk.LIMITS.sourceReadBatchBytes then
			invalid("requested data exceeds the source batch byte limit")
		end
		count += 1
		seen[refHex] = true
		requests[index] = { refHex = refHex, ref = ref, maxLen = maxLen }
	end
	if count ~= #entries then
		invalid("entries must be a dense array")
	end

	local parts = table.create(count)
	for index, request in ipairs(requests) do
		local part = readPart(activeSession, request.refHex, request.ref, 0, request.maxLen, now)
		parts[index] = {
			ref = request.refHex,
			data = part.data,
			totalBytes = part.totalBytes,
			eof = part.eof,
		}
	end
	return { parts = parts }
end

--- A legacy offset-based part or an ordered group of complete small sources.
function Bulk.ops.source_read(args: Args, _ctx)
	local activeSession = requireSession()
	local now = os.clock()
	sweepMinted(now)

	if args.entries ~= nil then
		if args.ref ~= nil or args.offset ~= nil or args.maxLen ~= nil then
			error(Error.new(Error.INVALID_ARGUMENT, "entries cannot be mixed with a single part"), 0)
		end
		return readBatch(activeSession, args.entries, now)
	end

	local refHex, ref = validateRefArg(args.ref)
	local offset = 0

	if args.offset ~= nil then
		if type(args.offset) ~= "number" or args.offset < 0 or args.offset % 1 ~= 0 then
			error(Error.new(Error.INVALID_ARGUMENT, "offset must be a non-negative integer"), 0)
		end

		offset = args.offset
	end

	local maxLen = Bulk.LIMITS.sourceReadMaxLen

	if args.maxLen ~= nil then
		if
			type(args.maxLen) ~= "number"
			or args.maxLen < 1
			or args.maxLen > Bulk.LIMITS.sourceReadMaxLen
			or args.maxLen % 1 ~= 0
		then
			error(Error.new(Error.INVALID_ARGUMENT, `maxLen must be an integer of 1-{Bulk.LIMITS.sourceReadMaxLen}`), 0)
		end

		maxLen = args.maxLen
	end

	return readPart(activeSession, refHex, ref, offset, maxLen, now)
end

return Bulk
