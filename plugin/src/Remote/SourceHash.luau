--!strict
-- The editor is always read first. The same source often comes back
-- immediately in the manifest, then again in verify. Reuse only the
-- digest of the exact bytes the caller supplied (including line endings).
local WSync = script:FindFirstAncestor("WSync")
local BufferHash = require(WSync.Remote.BufferHash)

local SourceHash = {}
local MAX_BYTES = 16 * 1024 * 1024
local MAX_ENTRIES = 4096
type Record = { text: string, digest: string }
local records: { [Instance]: Record } = setmetatable({}, { __mode = "k" }) :: any
local bytes = 0
local count = 0
local skipped = 0

function SourceHash.clear()
	table.clear(records)
	bytes = 0
	count = 0
	skipped = 0
end

-- Keep the resident set when a walk exceeds the budget. Clearing all
-- records at capacity makes a sequential scan of 4097 scripts miss on
-- every single read. Recount weak keys occasionally to reclaim space from
-- collected instances, with at most one table pass per cacheful of misses.
local function fits(size: number): boolean
	if size > MAX_BYTES then
		return false
	end
	if count < MAX_ENTRIES and bytes + size <= MAX_BYTES then
		return true
	end
	skipped += 1
	if skipped < MAX_ENTRIES then
		return false
	end

	count = 0
	bytes = 0
	skipped = 0
	for _, record in records do
		count += 1
		bytes += #record.text
	end
	return count < MAX_ENTRIES and bytes + size <= MAX_BYTES
end

--- The second result counts only bytes actually hashed so a warm verify
--- does not spend its hash budget again on unchanged scripts.
function SourceHash.hexWithWork(instance: Instance, text: string): (string, number)
	local old = records[instance]
	if old and old.text == text then
		return old.digest, 0
	end

	local digest = BufferHash.hex(buffer.fromstring(text))
	if old then
		records[instance] = nil
		bytes -= #old.text
		count -= 1
	end
	if fits(#text) then
		records[instance] = { text = text, digest = digest }
		bytes += #text
		count += 1
	end
	return digest, #text
end

function SourceHash.hex(instance: Instance, text: string): string
	return (SourceHash.hexWithWork(instance, text))
end

return SourceHash
