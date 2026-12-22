local WSync = script:FindFirstAncestor("WSync")
local App = WSync.App

local Fusion = require(WSync.Packages.Fusion)

local Theme = require(App.Theme)

local Spring = Fusion.Spring
local Computed = Fusion.Computed

return function(
	goal: Fusion.StateObject<Color3>,
	state: Fusion.Computed<Enum.GuiState>,
	speed: Fusion.CanBeState<number>?,
	damping: Fusion.CanBeState<number>?
): Fusion.Spring<Color3>
	return Spring(
		Computed(function(use)
			local goal = use(goal)
			local state = use(state)

			local dark = use(Theme.IsDark)
			if state == Enum.GuiState.Hover then
				return goal:Lerp(if dark then Color3.new(1, 1, 1) else Color3.new(), 0.08)
			elseif state == Enum.GuiState.Press then
				return goal:Lerp(Color3.new(), if dark then 0.22 else 0.14)
			end
			return goal
		end),
		speed or Theme.SpringSpeed,
		damping or Theme.SpringDamping
	)
end
