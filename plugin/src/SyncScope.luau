--!strict
-- Sync scope (Design §7.0 — the Studio-first ruling). The daemon's hello
-- (`GET /hello` JSON and the WS server hello) carries `scope: "code"|"full"`
-- (absent = full):
--
--   * `code` — the one syncing method: exactly `Folder`, `Script`,
--     `LocalScript`, `ModuleScript` participate in sync, in every direction;
--     folders count even when empty. Everything else is Studio-authoritative:
--     never written to disk, never deleted from Studio (the allowlist is the
--     structural KeepUnknowns guarantee). Connect is promptless — the daemon
--     auto-applies Studio → disk after the compare commit.
--   * `full` — the legacy power-user projection; the pre-ruling resolver flow
--     and settings semantics stay as they were.
--   * `rojo` — a team's Rojo 7 repository served the way Rojo serves it:
--     one-way, disk → Studio. The whole projection reaches Studio and disk
--     wins at connect (the daemon decides), Studio-only children are removed
--     unless `keepUnknowns` (Rojo's `ignoreUnknownInstances`) says otherwise,
--     and only properties the disk snapshot names are compared — Rojo never
--     resets what its files do not mention. No watcher, no syncback, no
--     prompts.
--
-- This module is the single owner of the allowlist, the current session's
-- scope, the fixed-value resolution for the settings §7.0 retires, and the
-- two Studio-side exclusion markers — the `AvoidSync` attribute and the
-- `--!ignoresync` source directive — that keep an instance out of sync. It is
-- deliberately require-free (the Protocol/Policy pattern) so a standalone
-- `luau` binary can load it for behavior tests (`plugin/tests/`); Core stamps
-- the scope after the hello and resets it on disconnect.

local SyncScope = {}

export type Scope = "code" | "full" | "rojo"

--- The code-scope class allowlist (pinned): the only classes that sync when
--- the daemon declares `scope: "code"`. `Folder` is unconditional — empty
--- folders sync too, which is exactly what the old `isScriptRelated` gate got
--- wrong for this mode.
---
--- The `StarterPlayerScripts` / `StarterCharacterScripts` containers are here
--- for the same reason `Folder` is: they are the path a script lives behind,
--- not content of their own. Leaving them out dropped every diff entry under
--- `StarterPlayer` from the upload, so the daemon saw that subtree as already
--- in sync and never wrote those scripts to disk. They are structural only —
--- Studio always provides them, so they are created as plain directories and
--- never deleted from Studio.
SyncScope.CODE_CLASSES = {
	Folder = true,
	Script = true,
	LocalScript = true,
	ModuleScript = true,
	StarterPlayerScripts = true,
	StarterCharacterScripts = true,
} :: { [string]: boolean }

local current: Scope = "full"

--- Map a hello `scope` field onto a scope: only an explicit `"code"` or
--- `"rojo"` opts in; absent or anything else means full (pinned contract).
function SyncScope.normalize(value: any): Scope
	if value == "code" or value == "rojo" then
		return value
	end

	return "full"
end

--- Stamp the session scope (Core, right after the transport hello resolves).
function SyncScope.set(value: any)
	current = SyncScope.normalize(value)
end

--- Back to the full-scope default (Core stop / fresh connect attempt).
function SyncScope.reset()
	current = "full"
end

function SyncScope.get(): Scope
	return current
end

function SyncScope.isCode(): boolean
	return current == "code"
end

function SyncScope.isRojo(): boolean
	return current == "rojo"
end

--- Whether Studio-side instances of this class are pushed to the daemon
--- (live syncback). Code and Rojo scope push the code classes only — Rojo's
--- files carry nothing else; full scope pushes everything.
function SyncScope.syncsBackClass(className: string?): boolean
	if current == "full" then
		return true
	end

	return SyncScope.isCodeClass(className)
end

--- Whether a connect diff resets a property the disk snapshot does not name
--- to its default. Rojo never touches a property its files do not mention.
function SyncScope.resetsUnnamedProperties(): boolean
	return current ~= "rojo"
end

--- Is this class inside the code-scope allowlist?
function SyncScope.isCodeClass(className: string?): boolean
	return className ~= nil and SyncScope.CODE_CLASSES[className] == true
end

--------------------------------------------------------------------------------
-- The `AvoidSync` attribute (Design §4.3)
--------------------------------------------------------------------------------

--- An instance of any class whose boolean `AvoidSync` attribute is `true`
--- stays in Studio, together with everything under it: never written to
--- disk, never pushed over from disk, never counted by the connect diff. The
--- Studio-side counterpart of `ignoreGlobs` — set from the Properties panel
--- or `wsync attr set`, no file edit needed — and the marker already used
--- by existing places.
SyncScope.AVOID_SYNC_ATTRIBUTE = "AvoidSync"

--- Does this attribute value opt the instance out? Exactly the boolean
--- `true` does; a string `"true"`, a number, or an absent attribute do not —
--- the attribute is documented as boolean, and a lenient reading would make
--- a typo in the Properties panel silently take a subtree out of sync.
function SyncScope.attributeAvoidsSync(value: any): boolean
	return value == true
end

--------------------------------------------------------------------------------
-- The `--!ignoresync` source directive (Design §4.3)
--------------------------------------------------------------------------------

--- A script that carries `--!ignoresync` on its own line within its first
--- `IGNORE_DIRECTIVE_LINES` lines stays in Studio, together with everything
--- under it: never written to disk, never pushed over from disk, and none of
--- its bytes count against the transfer bounds. The Studio-side counterpart
--- of `ignoreGlobs` for the one exclusion the body of the script itself is
--- the reason for — bulk data kept in string literals, far past what a
--- per-root transfer should carry.
SyncScope.IGNORE_DIRECTIVE = "--!ignoresync"
SyncScope.IGNORE_DIRECTIVE_LINES = 10

--- Does this source carry the directive? Leading whitespace is allowed, the
--- match is case-insensitive, and the directive must end the line or be
--- followed by whitespace (`--!ignoresyncing` is not it). Only the first
--- `IGNORE_DIRECTIVE_LINES` lines are looked at, and nothing past the line
--- being looked at is copied — a script this exists for may have a
--- megabytes-long line right after the header, and this runs on every
--- source edit.
function SyncScope.sourceIgnoresSync(source: string): boolean
	local directive = SyncScope.IGNORE_DIRECTIVE
	local position = 1

	for _ = 1, SyncScope.IGNORE_DIRECTIVE_LINES do
		local newline = string.find(source, "\n", position, true)
		local lineEnd = if newline then newline - 1 else #source
		local start = string.find(source, "%S", position)

		if start ~= nil and start <= lineEnd then
			local candidate = string.lower(string.sub(source, start, start + #directive - 1))
			local after = string.sub(source, start + #directive, start + #directive)

			if candidate == directive and (after == "" or string.find(after, "%s") == 1) then
				return true
			end
		end

		if newline == nil then
			break
		end

		position = newline + 1
	end

	return false
end

--------------------------------------------------------------------------------
-- Retired settings (Design §7.0: "no settings")
--------------------------------------------------------------------------------

--- Fixed-value resolution for the nine settings §7.0 retires. Returns
--- `(true, value)` when `setting` is retired — the value applies regardless
--- of any stored override — or `(false, nil)` for live settings. Two return
--- values because `false` is a legitimate fixed value (SyncbackProperties).
function SyncScope.resolveRetired(setting: string, scope: Scope): (boolean, any)
	if setting == "TwoWaySync" then
		-- Two-way sync is the product's point — except on Rojo scope, which is
		-- one-way like Rojo itself: nothing in Studio is ever sent to disk.
		return true, scope ~= "rojo"
	elseif setting == "InitialSyncPriority" then
		-- Only the full-scope legacy resolver path reads it; fixed "Server".
		return true, "Server"
	elseif setting == "SyncbackProperties" then
		return true, false
	elseif setting == "LiveHydrate" then
		return true, true
	elseif setting == "OverridePackages" then
		return true, true
	elseif setting == "OnlyCodeMode" then
		-- Superseded by the hello scope — derived, never stored.
		return true, scope ~= "full"
	elseif setting == "DisplayPrompts" then
		-- A code-scope connect never prompts (discovery's strict GameId match
		-- replaced the mismatch prompt), and Rojo scope syncs like Rojo — a
		-- `git pull` of fifty files must not stop at a dialog; the full-scope
		-- legacy flow keeps the pre-ruling default.
		return true, if scope == "full" then "Always" else "Never"
	elseif setting == "ChangesThreshold" then
		-- Ignored on code and Rojo scope: incoming syncs auto-apply (the
		-- daemon-side conflict engine is the guard). Full scope keeps the
		-- default gate.
		return true, if scope == "full" then 5 else math.huge
	elseif setting == "KeepUnknowns" then
		-- Effectively true on code scope — non-code instances are never
		-- deleted, guaranteed structurally by the allowlist. Full scope keeps
		-- the pre-ruling default so its divergence diff still enumerates
		-- unknowns.
		return true, scope == "code"
	end

	return false, nil
end

--------------------------------------------------------------------------------
-- Diff-entry filtering (the plugin-side half of the compare upload contract)
--------------------------------------------------------------------------------

type MappedEntries = {
	entries: { any },
	pendingRemovals: { [string]: any },
	skipped: number,
}

--- Filter a mapped `/compare` upload (Divergence Protocol `MappedEntries`)
--- down to the code-scope allowlist: only the four classes enter the upload,
--- and pending Studio-only removals whose entries were dropped are unregistered
--- with them (a Part never becomes a transfer target). The daemon drops
--- out-of-scope entries too — this is the plugin-side half of that contract.
--- Returns the filtered set and the dropped-entry count.
function SyncScope.filterMappedEntries(mapped: MappedEntries): (MappedEntries, number)
	local entries = {}
	local pendingRemovals = {}
	local dropped = 0

	for _, entry in mapped.entries do
		if SyncScope.isCodeClass((entry :: any).class) then
			table.insert(entries, entry)

			local ref = (entry :: any).ref
			local pending = if ref ~= nil then mapped.pendingRemovals[ref] else nil

			if pending ~= nil then
				pendingRemovals[ref] = pending
			end
		else
			dropped += 1
		end
	end

	return {
		entries = entries,
		pendingRemovals = pendingRemovals,
		skipped = mapped.skipped,
	}, dropped
end

return SyncScope
