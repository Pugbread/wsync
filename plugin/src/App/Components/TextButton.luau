local WSync = script:FindFirstAncestor("WSync")
local App = WSync.App
local Components = App.Components
local Util = Components.Util

local Fusion = require(WSync.Packages.Fusion)

local Theme = require(App.Theme)
local animate = require(Util.animate)
local stripProps = require(Util.stripProps)
local getTextSize = require(Util.getTextSize)
local getState = require(Util.getState)

local Border = require(Components.Border)

local New = Fusion.New
local Value = Fusion.Value
local Hydrate = Fusion.Hydrate
local OnEvent = Fusion.OnEvent
local Computed = Fusion.Computed
local Children = Fusion.Children

local COMPONENT_ONLY_PROPS = {
	"Activated",
	"Solid",
	"SolidColor",
	"Enabled",
}

type Props = {
	Activated: (() -> ())?,
	Solid: Fusion.CanBeState<boolean>?,
	SolidColor: Fusion.CanBeState<Color3>?,
	Enabled: Fusion.CanBeState<boolean>?,
	[any]: any,
}

return function(props: Props): TextButton
	local enabled = if props.Enabled == nil then true else props.Enabled
	local solidColor = props.SolidColor or Theme.Colors.Brand
	local isHovered = Value(false)
	local isPressed = Value(false)

	local state = getState({
		Hovered = isHovered,
		Pressed = isPressed,
	})

	local color = animate(
		Computed(function(use)
			return use(enabled) and use(props.Solid) and use(solidColor) or use(Theme.Colors.ActiveBackground)
		end),
		state
	)

	local size = props.Size
		or Computed(function(use)
			local text = use(props.Text)
			local size = getTextSize(text, Theme.TextSize.Medium, Theme.Fonts.Enums.Bold)

			return UDim2.fromOffset(math.max(40, size.X + 26), Theme.CompSizeY.Large)
		end)

	return Hydrate(New "TextButton" {
		Text = "Button",
		FontFace = Theme.Fonts.Medium,
		AutoButtonColor = false,
		Active = enabled,
		Selectable = enabled,
		TextSize = Theme.TextSize.Medium,
		Size = size,
		BackgroundColor3 = color,
		TextColor3 = Computed(function(use)
			if not use(enabled) then
				return use(Theme.Colors.TextDimmed)
			end
			return use(props.Solid) and use(Theme.Colors.TextBranded) or use(Theme.Colors.Text)
		end),
		[OnEvent "InputBegan"] = function(input)
			if input.UserInputType == Enum.UserInputType.MouseMovement then
				isHovered:set(true)
			elseif input.UserInputType == Enum.UserInputType.MouseButton1 then
				isPressed:set(true)
			end
		end,
		[OnEvent "InputEnded"] = function(input)
			if input.UserInputType == Enum.UserInputType.MouseMovement then
				isHovered:set(false)
			elseif input.UserInputType == Enum.UserInputType.MouseButton1 then
				isPressed:set(false)
			end
		end,
		[OnEvent "Activated"] = function()
			if Fusion.peek(enabled) and props.Activated then
				props.Activated()
			end
		end,
		[Children] = {
			Border {
				Transparency = Computed(function(use)
					return if use(props.Solid) then 1 else 0
				end),
			},
		},
	})(stripProps(props, COMPONENT_ONLY_PROPS))
end
