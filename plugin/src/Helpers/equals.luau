--!strict

local function fuzzy(a: number, b: number): boolean
	return math.abs(a - b) < 0.0001
end

local function componentEq(a: { number }, b: { number }): boolean
	for i, aComp in a do
		if not fuzzy(aComp, b[i]) then
			return false
		end
	end

	return true
end

local function equals(a: any, b: any): boolean
	if a == b then
		return true
	end

	local tA, tB = typeof(a), typeof(b)

	if tA == "number" and tB == "number" then
		return fuzzy(a, b)
	elseif tA == "CFrame" and tB == "CFrame" then
		return componentEq({ a:components() }, { b:components() })
	elseif tA == "Vector3" and tB == "Vector3" then
		return componentEq({ a.X, a.Y, a.Z }, { b.X, b.Y, b.Z })
	elseif tA == "Vector2" and tB == "Vector2" then
		return componentEq({ a.X, a.Y }, { b.X, b.Y })
	elseif tA == "Color3" and tB == "Color3" then
		return componentEq({ a.R, a.G, a.B }, { b.R, b.G, b.B })
	elseif tA == "EnumItem" and tB == "number" then
		return a.Value == b
	elseif tA == "number" and tB == "EnumItem" then
		return a == b.Value
	elseif tA == "table" and tB == "table" then
		if #a ~= #b then
			return false
		end

		-- Plain attribute maps and arrays have unique, directly addressable
		-- keys. Numeric keys also compare against nearby numbers and enums,
		-- so only index them directly when the other keys are unambiguous.
		local plain = getmetatable(a) == nil and getmetatable(b) == nil
		local integral = plain
		local count = 0
		for key in b do
			count += 1
			if integral then
				local kind = typeof(key)
				if kind == "EnumItem" or (kind == "number" and key % 1 ~= 0) then
					integral = false
				end
			end
		end

		for kA, vA in a do
			count -= 1
			if count < 0 then
				return false
			end

			local kind = typeof(kA)
			if plain and (kind == "string" or kind == "boolean" or (integral and kind == "number" and kA % 1 == 0)) then
				local value = rawget(b, kA)
				if value == nil or not equals(vA, value) then
					return false
				end
			else
				-- Preserve deep key equality and custom iteration semantics.
				local found = false
				for kB, vB in b do
					if equals(kA, kB) then
						if not equals(vA, vB) then
							return false
						end
						found = true
						break
					end
				end
				if not found then
					return false
				end
			end
		end

		return count == 0
	elseif tA == "buffer" and tB == "buffer" then
		return buffer.tostring(a) == buffer.tostring(b)
	end

	return false
end

return equals
