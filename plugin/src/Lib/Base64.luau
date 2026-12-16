--!strict
-- Pure-Luau base64 codec (RFC 4648, standard alphabet with padding). The
-- encoder carries raw byte parts inside JSON frames (`source_read`,
-- `capture_read`, `clipboard_read`); the decoder accepts the
-- `clipboard_paste_chunk` payloads coming back the other way.
--
-- The existing Lib/Dom/base64 wraps Roblox's EncodingService and therefore
-- only runs inside Studio; this module has no requires and no Roblox APIs so
-- it loads under a standalone `luau` binary and is unit-tested against the
-- RFC 4648 vectors (see the wave-4/wave-5 test suites).

local Base64 = {}

local ALPHABET = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"

-- Each 12-bit half of a three-byte word maps to two ASCII bytes.
-- Pack them little-endian for writeu16, avoiding a temporary string per
-- triplet and a second pass to concatenate the output.
local PAIRS: { [number]: number } = table.create(4096)
local VALUES: { [number]: number } = {}
for high = 0, 63 do
	local first = string.byte(ALPHABET, high + 1)
	VALUES[first] = high
	for low = 0, 63 do
		PAIRS[high * 64 + low] = first + 256 * string.byte(ALPHABET, low + 1)
	end
end

--- Encode a byte string as base64 (with padding).
function Base64.encode(input: string): string
	local length = #input
	local out = buffer.create(math.ceil(length / 3) * 4)
	local wholeEnd = length - length % 3
	local pos = 0
	for offset = 1, wholeEnd, 3 do
		local a, b, c = string.byte(input, offset, offset + 2)
		local word = a * 65536 + b * 256 + c
		buffer.writeu16(out, pos, PAIRS[bit32.rshift(word, 12)])
		buffer.writeu16(out, pos + 2, PAIRS[bit32.band(word, 4095)])
		pos += 4
	end
	if wholeEnd < length then
		local a, b = string.byte(input, wholeEnd + 1, length)
		local word = a * 65536 + (b or 0) * 256
		buffer.writeu16(out, pos, PAIRS[bit32.rshift(word, 12)])
		buffer.writeu8(out, pos + 2, if b then bit32.band(PAIRS[bit32.band(word, 4095)], 255) else 61)
		buffer.writeu8(out, pos + 3, 61) -- '='
	end
	return buffer.tostring(out)
end

--- Decode a base64 string (strict RFC 4648: standard alphabet, `=` padding,
--- no whitespace). Returns the decoded bytes, or nil when the input is
--- malformed — the caller owns turning that into a typed error.
function Base64.decode(input: string): string?
	if type(input) ~= "string" or #input % 4 ~= 0 then
		return nil
	end

	if input == "" then
		return ""
	end

	local length = #input
	local padding = 0

	if input:sub(length, length) == "=" then
		padding = if input:sub(length - 1, length - 1) == "=" then 2 else 1
	end

	local out = buffer.create(length / 4 * 3 - padding)
	local pos = 0
	local dataEnd = length - (if padding > 0 then 4 else 0)

	for offset = 1, dataEnd, 4 do
		local byte1, byte2, byte3, byte4 = string.byte(input, offset, offset + 3)
		local value1, value2, value3, value4 = VALUES[byte1], VALUES[byte2], VALUES[byte3], VALUES[byte4]

		if value1 == nil or value2 == nil or value3 == nil or value4 == nil then
			return nil
		end

		local word = value1 * 262144 + value2 * 4096 + value3 * 64 + value4

		buffer.writeu8(out, pos, bit32.rshift(word, 16))
		buffer.writeu8(out, pos + 1, bit32.rshift(word, 8))
		buffer.writeu8(out, pos + 2, word)
		pos += 3
	end

	if padding > 0 then
		local byte1, byte2, byte3 = string.byte(input, dataEnd + 1, dataEnd + 3)
		local value1, value2 = VALUES[byte1], VALUES[byte2]

		if value1 == nil or value2 == nil then
			return nil
		end

		if padding == 2 then
			-- One decoded byte: the low 4 bits of the second character must be
			-- zero for a canonical encoding
			if value2 % 16 ~= 0 then
				return nil
			end

			buffer.writeu8(out, pos, value1 * 4 + math.floor(value2 / 16))
		else
			local value3 = VALUES[byte3]

			if value3 == nil or value3 % 4 ~= 0 then
				return nil
			end

			local word = value1 * 262144 + value2 * 4096 + value3 * 64

			buffer.writeu8(out, pos, bit32.rshift(word, 16))
			buffer.writeu8(out, pos + 1, bit32.rshift(word, 8))
		end
	end

	return buffer.tostring(out)
end

return Base64
