--!strict
-- Ref hex codec for the protocol-v1 boundary (Design §4.1).
--
-- Core keeps using Argon's 16-byte buffer Refs internally; the JSON wire
-- format encodes every Ref as a 32-char lowercase hex string. Conversion
-- happens exclusively at the transport boundary (Transport/WebSocket), so
-- nothing above the transport ever sees a hex ref.

local Hex = {}

-- The all-zeros ref is the "root" sentinel (Design §4.1)
Hex.ZERO = string.rep("0", 32)

-- Packed in the same byte order as buffer.writeu16. Read each hex
-- character once on decode, validating it as we go.
local BYTE_TO_HEX: { [number]: number } = {}
local NIBBLE: { [number]: number } = {}
for byte = 0, 255 do
	local first, second = string.byte(string.format("%02x", byte), 1, 2)
	BYTE_TO_HEX[byte] = first + second * 256
end
for digit = 0, 15 do
	NIBBLE[string.byte(string.format("%x", digit))] = digit
	NIBBLE[string.byte(string.format("%X", digit))] = digit
end

local function encodeBytes(bytes: buffer, count: number): string
	local out = buffer.create(count * 2)
	for i = 0, count - 1 do
		buffer.writeu16(out, 2 * i, BYTE_TO_HEX[buffer.readu8(bytes, i)])
	end
	return buffer.tostring(out)
end

--- Encode a 16-byte buffer Ref as a 32-char lowercase hex string.
function Hex.encode(ref: buffer): string
	return encodeBytes(ref, 16)
end

--- Encode a complete binary digest using the same byte lookup.
function Hex.bytes(bytes: buffer): string
	return encodeBytes(bytes, buffer.len(bytes))
end

--- Decode a 32-char hex string into a 16-byte buffer Ref, or nil when malformed
function Hex.decode(hex: any): buffer?
	if type(hex) ~= "string" or #hex ~= 32 then
		return nil
	end

	local buf = buffer.create(16)
	for i = 0, 15 do
		local a, b = string.byte(hex, 2 * i + 1, 2 * i + 2)
		local high, low = NIBBLE[a], NIBBLE[b]
		if not high or not low then
			return nil
		end
		buffer.writeu8(buf, i, high * 16 + low)
	end
	return buf
end

return Hex
