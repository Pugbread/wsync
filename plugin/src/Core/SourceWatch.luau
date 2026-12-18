-- What both sides last had as each synced script's text, so a script that
-- drifted is noticed no matter why the event for it never came.
--
-- Syncback runs on change events, and events are not the whole truth: a
-- teammate's edit in a Team Create place can land without one, one that fires
-- next to an incoming sync is indistinguishable from that sync's echo, and an
-- `UpdateSourceAsync` that does nothing leaves a disk edit out of Studio with
-- nobody told. Comparing the text itself covers all three. Reading every
-- script is a few milliseconds for a thousand of them, so `scan` simply does.
--
-- Two kinds of drift come out of it, and they go opposite ways:
--
--   * Studio's text is something neither side has agreed on → an edit that was
--     missed, to push like any other;
--   * Studio's text is still what it was before a disk edit was applied → the
--     write did not take, to apply again. Pushing it would put the old text
--     back on disk.
--
-- A difference only counts once it was seen twice in a row: one that is merely
-- in flight, or still being typed, is gone or different by the next scan.

local WSync = script:FindFirstAncestor("WSync")

local Dom = require(WSync.Lib.Dom)

-- Writes that keep not taking are given up on (and reported), not retried
-- forever
local MAX_RETRIES = 3

export type Lost = { instance: Instance, text: string }

export type Drift = {
	edited: { Instance },
	lost: { Lost },
	--- Scripts whose disk text Studio refused `MAX_RETRIES` times, once each
	refused: { Instance },
}

type Applied = {
	text: string,
	--- Every text Studio held while this write (and any it replaced) was
	--- still on its way
	before: { [string]: boolean },
	retries: number,
}

local function normalize(text: string): string
	return if string.find(text, "\r", 1, true) then (string.gsub(text, "\r\n", "\n")) else text
end

local function read(instance: Instance): string?
	local ok, text = Dom.readProperty(instance, "Source")

	return if ok and type(text) == "string" then normalize(text) else nil
end

local SourceWatch = {}
SourceWatch.__index = SourceWatch

function SourceWatch.new(tree)
	local function weak()
		return setmetatable({}, { __mode = "k" }) :: any
	end

	return setmetatable({
		tree = tree,
		-- `false`: known to differ from disk (a push that failed)
		known = weak() :: { [Instance]: string | boolean },
		applied = weak() :: { [Instance]: Applied },
		suspect = weak() :: { [Instance]: string },
	}, SourceWatch)
end

--- The script's current text was pushed to disk.
function SourceWatch:pushed(instance: Instance)
	if not instance:IsA("LuaSourceContainer") then
		return
	end

	self.known[instance] = read(instance)
	self.applied[instance] = nil
	self.suspect[instance] = nil
end

--- The push did not reach the daemon after all.
function SourceWatch:pushFailed(instance: Instance)
	if instance:IsA("LuaSourceContainer") then
		self.known[instance] = false
	end
end

--- Disk text is about to be written to the script. Call before writing: what
--- Studio holds right now is how a write that never took is recognized.
function SourceWatch:applying(instance: Instance, text: string)
	if not instance:IsA("LuaSourceContainer") then
		return
	end

	text = normalize(text)

	local current = read(instance)
	local previous = self.applied[instance]
	local before = {}

	-- The write this one replaces may still land, and then it is no edit either
	if previous and current ~= previous.text then
		before = previous.before
		before[previous.text] = true
	end

	if current ~= nil and current ~= text then
		before[current] = true
	end

	before[text] = nil

	self.known[instance] = text
	self.suspect[instance] = nil
	self.applied[instance] = { text = text, before = before, retries = 0 }
end

--- Is a change event for this script only the echo of what disk sent? Writes
--- land on their own threads, so the echo can come long after the sync, and
--- pushing it would put a text the file has moved past back on disk.
function SourceWatch:isEcho(instance: Instance): boolean
	local known = self.known[instance]

	if known == nil or known == false then
		return false
	end

	local text = read(instance)
	local applied = self.applied[instance]

	return text ~= nil and (known == text or (applied ~= nil and applied.before[text] == true))
end

--- Compare every tracked script. A script seen for the first time is taken as
--- agreed: it was paired by a connect, which settles every difference.
function SourceWatch:scan(): Drift
	local drift: Drift = { edited = {}, lost = {}, refused = {} }

	for instance in self.tree.idMap do
		if not instance:IsA("LuaSourceContainer") then
			continue
		end

		local text = read(instance)

		if text == nil then
			continue
		end

		local known = self.known[instance]

		if known == nil then
			self.known[instance] = text
			continue
		end

		if known == text then
			self.suspect[instance] = nil
			self.applied[instance] = nil
			continue
		end

		if self.suspect[instance] ~= text then
			self.suspect[instance] = text
			continue
		end

		local applied = self.applied[instance]

		if applied and applied.before[text] then
			if applied.retries < MAX_RETRIES then
				applied.retries += 1
				self.suspect[instance] = nil
				table.insert(drift.lost, { instance = instance, text = applied.text })
			elseif applied.retries == MAX_RETRIES then
				applied.retries += 1
				table.insert(drift.refused, instance)
			end
		else
			table.insert(drift.edited, instance)
		end
	end

	return drift
end

return SourceWatch
