-- Exercise the same codecs, captures and read ops used by a real pull.
local Base64 = require(ref("Base64"))
local Hex = require(ref("Hex"))
local Sha256 = require(ref("Sha256"))
local SourceHash = require(ref("SourceHash"))
local Cache = require(ref("SourceCache"))
local Bulk = require(ref("Bulk"))

local raw = ""
for byte = 0, 255 do
	raw ..= string.char(byte)
	if #raw % 16 == 0 then
		local chunk = raw:sub(-16)
		local encoded = Hex.encode(buffer.fromstring(chunk))
		assert(#encoded == 32 and encoded == encoded:lower())
		assert(buffer.tostring(Hex.decode(encoded:upper())) == chunk)
	end
	local encoded = Base64.encode(raw)
	assert(Base64.decode(encoded) == raw)
end
assert(Hex.decode(string.rep("0", 31) .. "g") == nil)
assert(Hex.decode(string.rep("z", 32)) == nil)
assert(Hex.decode("abcd") == nil and Hex.decode(false) == nil)
for plain, encoded in
	{ [""] = "", f = "Zg==", fo = "Zm8=", foo = "Zm9v", foob = "Zm9vYg==", fooba = "Zm9vYmE=", foobar = "Zm9vYmFy" }
do
	assert(Base64.encode(plain) == encoded and Base64.decode(encoded) == plain)
end
for _, bad in { "a", "Zg=", "Zg *", "Zg\n=", "AB==", "Zm9=", "=m9v", "ZZ==Zg==", "====", "wAA-" } do
	assert(Base64.decode(bad) == nil)
end

local cache = Cache.new()
local entry = Cache.capture(cache, "a", "1234", "one", 0)
Cache.capture(cache, "b", "old", "two", 0)
assert(Cache.get(cache, "a", 60) == entry)
assert(Cache.read(cache, "a", 0, 2, 61).data == "12")
assert(cache.entries.b == nil and cache.entries.a == entry)
assert(Cache.read(cache, "a", 2, 2, 121).eof)
assert(Cache.get(cache, "a", 121) == nil)
Cache.capture(cache, "a", "before", "one", 125)
Cache.capture(cache, "a", "after", "two", 175)
assert(Cache.get(cache, "a", 190).bytes == "after")
Cache.capture(cache, "b", "old", "three", 150)
Cache.sweep(cache, 211)
assert(cache.entries.b == nil and cache.entries.a ~= nil)
Cache.clear(cache)
assert(next(cache.entries) == nil)

local game = Fakes.installGlobals()
local root = Fakes.new("Folder", "Root", game)
local a = Fakes.new("ModuleScript", "A", root)
local b = Fakes.new("ModuleScript", "B", root)
a.Source = "abc"
b.Source = ""
local abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
assert(SourceHash.hex(a, a.Source) == abc and SourceHash.hex(a, a.Source) == abc)
assert(SourceHash.hex(a, "xyz") == Sha256.hash("xyz"))
assert(SourceHash.hex(a, "x\r\n") ~= SourceHash.hex(a, "x\n"))

local rootId = string.rep("f", 32)
Bulk.attach({
	getInstanceForRef = function(id)
		return if Hex.encode(id) == rootId then root else nil
	end,
	getRefForInstance = function() end,
	resolvePendingRemoval = function() end,
	pendingRefForInstance = function() end,
	snapshotProperties = function()
		return {}
	end,
	shouldSyncProperties = function()
		return true
	end,
	isExcluded = function()
		return false
	end,
})
local response = Bulk.ops.read_subtree({ ref = rootId })
assert(response.sourceReadBatch == 1)
local one, two = response.snapshot.children[1].id, response.snapshot.children[2].id
assert(response.snapshot.sources[one].sha256 == abc and response.snapshot.sources[two].bytes == 0)
a.Source = "xyz"
local first = { ref = one, maxLen = 3 }
local second = { ref = two, maxLen = 1 }
local function invalid(args)
	local ok, err = pcall(Bulk.ops.source_read, args)
	assert(not ok and err.code == "INVALID_ARGUMENT")
end
invalid({ entries = {} })
invalid({ entries = { first, { ref = one:upper(), maxLen = 1 } } })
invalid({ entries = { first, { ref = two, maxLen = 0 } } })
invalid({ entries = { first, { ref = two, maxLen = 1, offset = 2 } } })
invalid({ entries = { first, { ref = two, maxLen = 65537 } } })
invalid({ entries = { first, nope = second } })
invalid({ entries = { first, second }, ref = one })
invalid({ entries = table.create(65, first) })
local huge = {}
for index = 1, 5 do
	huge[index] = { ref = string.format("%032x", index), maxLen = 65536 }
end
invalid({ entries = huge })

-- Invalid requests cannot partially consume a capture. Serve the original
-- draft first, then recapture the edited bytes on the next single-part read.
local parts = Bulk.ops.source_read({ entries = { second, first } }).parts
assert(#parts == 2 and parts[1].ref == two and parts[1].data == "" and parts[1].eof)
assert(parts[2].ref == one and parts[2].totalBytes == 3 and parts[2].eof)
assert(Base64.decode(parts[2].data) == "abc")
local start = Bulk.ops.source_read({ ref = one, maxLen = 2 })
assert(not start.eof and Base64.decode(start.data) == "xy")
a.Source = "newer"
local last = Bulk.ops.source_read({ ref = one, offset = 2 })
assert(last.eof and Base64.decode(last.data) == "z")
Bulk.onTransportDisconnect()
local ok, err = pcall(Bulk.ops.source_read, { ref = one })
assert(not ok and err.code == "NOT_FOUND")
Bulk.detach()
