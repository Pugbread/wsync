-- A fake native hash lets the scenario count real hash requests without
-- depending on the standalone runtime's service support.
local raw = buffer.create(32)
local expected = ""
for i = 0, 31 do
	buffer.writeu8(raw, i, i * 8)
	expected ..= string.format("%02x", i * 8)
end
local calls = 0
Enum = { HashAlgorithm = { Sha256 = "sha256" } }
Fakes.services.EncodingService = {
	ComputeBufferHash = function(_, _, kind)
		assert(kind == "sha256")
		calls += 1
		return raw
	end,
}
local Hash = require(ref("SourceHash"))
local BufferHash = require(ref("BufferHash"))
local Sha256 = require(ref("Sha256"))
local keys = {}
for index = 1, 4097 do
	keys[index] = {}
	assert(Hash.hex(keys[index], tostring(index)) == expected)
end
assert(calls == 4097)
for index = 1, 4097 do
	assert(Hash.hex(keys[index], tostring(index)) == expected)
end
assert(calls == 4098)
-- Same size with different contents must invalidate a resident entry.
local _, work = Hash.hexWithWork(keys[1], "x")
assert(work == 1 and calls == 4099)
assert(Hash.hex(keys[1], "x") == expected and calls == 4099)
Hash.clear()
local large = string.rep("x", 1024 * 1024)
for index = 1, 17 do
	Hash.hex(keys[index], large)
end
local _, first = Hash.hexWithWork(keys[1], large)
local _, overflow = Hash.hexWithWork(keys[17], large)
assert(first == 0 and overflow == #large)
Hash.clear()
local _, afterClear = Hash.hexWithWork(keys[1], large)
assert(afterClear == #large)

Fakes.services.EncodingService.ComputeBufferHash = function()
	return buffer.create(31)
end
assert(BufferHash.hex(buffer.fromstring("abc")) == Sha256.hash("abc"))
Fakes.services.EncodingService.ComputeBufferHash = function()
	error("unavailable")
end
assert(BufferHash.hex(buffer.fromstring("xyz")) == Sha256.hash("xyz"))
