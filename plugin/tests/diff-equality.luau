-- Diffing attributes, tags and refs uses deep equality, including fuzzy
-- numeric comparisons and exotic keys for property representations.
local equals = require(ref("equals"))
assert(equals({ enabled = false, count = 4 }, { count = 4.00001, enabled = false }))
assert(not equals({ first = false }, { second = false }))
assert(not equals({ k = 1 }, { k = 1, other = true }))
assert(not equals({ k = 1, other = true }, { k = 1 }))
assert(not equals({ k = 1 }, { k = 1.001 }))
assert(
	equals({ tags = { "one", "two" }, [false] = { color = 1 } }, { [false] = { color = 1 }, tags = { "one", "two" } })
)
assert(not equals({ "one", "two" }, { "two", "one" }))
assert(equals({ [7] = "value" }, { [7.00001] = "value" }))
assert(equals({ [7.00001] = "value" }, { [7] = "value" }))
assert(not equals({ [7.001] = "value" }, { [7] = "value" }))
assert(equals({ [{ id = 3 }] = true }, { [{ id = 3 }] = true }))
assert(equals({ [buffer.fromstring("ref")] = true }, { [buffer.fromstring("ref")] = true }))
local indexed = setmetatable({ real = 1 }, { __index = { ghost = 1 } })
assert(not equals({ ghost = 1 }, indexed))
local function custom(values)
	return setmetatable({}, {
		__iter = function()
			return next, values
		end,
	})
end
assert(equals(custom({ a = true }), custom({ a = true })))
assert(not equals(custom({ a = true }), custom({ b = true })))
local a, b = {}, {}
for i = 1, 1024 do
	a["Key" .. i] = { i, false, "value" }
	b["Key" .. i] = { i, false, "value" }
end
assert(equals(a, b))
b.Key912[2] = true
assert(not equals(a, b))
