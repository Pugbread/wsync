local WSync = script:FindFirstAncestor("WSync")
local Components = WSync.App.Components
local Fusion = require(WSync.Packages.Fusion)
local Theme = require(WSync.App.Theme)
local Border = require(Components.Border)
local Container = require(Components.Container)
local Corner = require(Components.Corner)
local List = require(Components.List)
local Padding = require(Components.Padding)
local Panel = require(Components.Panel)
local Text = require(Components.Text)

local New, Value, Computed = Fusion.New, Fusion.Value, Fusion.Computed
local Children, OnEvent = Fusion.Children, Fusion.OnEvent
local colors = Theme.Colors

local function option(index, folder, props)
	local hovered = Value(false)
	local selected = Computed(function(use)
		return use(props.Selected) == folder.id
	end)
	local accent = Computed(function(use)
		return if use(selected) then use(colors.Accent) else use(colors.TextDimmed)
	end)
	local trailing = if folder.isDefault then 95 else 40

	return New "TextButton" {
		Name = "Folder" .. index,
		LayoutOrder = index + 1,
		Size = UDim2.new(1, 0, 0, 44),
		AutomaticSize = Enum.AutomaticSize.Y,
		Text = "",
		AutoButtonColor = false,
		BorderSizePixel = 0,
		BackgroundColor3 = Computed(function(use)
			if use(selected) then
				return use(colors.Selected)
			end
			return if use(hovered) then use(colors.Hover) else use(colors.ActiveBackground)
		end),
		[OnEvent "MouseEnter"] = function()
			hovered:set(true)
		end,
		[OnEvent "MouseLeave"] = function()
			hovered:set(false)
		end,
		[OnEvent "Activated"] = function()
			props.Choose(folder.id)
		end,
		[Children] = {
			Border {
				Color = Computed(function(use)
					return if use(selected) then use(colors.Accent) else use(colors.Border)
				end),
			},
			Container {
				Name = "Icon",
				Position = UDim2.new(0, 12, 0.5, -8),
				Size = UDim2.fromOffset(18, 16),
				AutomaticSize = Enum.AutomaticSize.None,
				[Children] = {
					New "Frame" {
						Size = UDim2.fromOffset(9, 6),
						BorderSizePixel = 0,
						BackgroundColor3 = accent,
						[Children] = Corner { Radius = 2 },
					},
					New "Frame" {
						Position = UDim2.fromOffset(0, 3),
						Size = UDim2.fromOffset(18, 13),
						BorderSizePixel = 0,
						BackgroundColor3 = accent,
						[Children] = Corner { Radius = 2 },
					},
				},
			},
			Text {
				Name = "Name",
				Text = folder.name,
				Font = Theme.Fonts.Medium,
				TextSize = 15,
				Position = UDim2.fromOffset(40, 0),
				Size = UDim2.new(1, -40 - trailing, 0, 44),
				AutomaticSize = Enum.AutomaticSize.Y,
				TextWrapped = true,
				RichText = false,
				[Children] = Padding { Vertical = 10 },
			},
			if folder.isDefault
				then Text {
					Name = "Default",
					Text = "Default",
					TextSize = 13,
					Color = colors.TextDimmed,
					Position = UDim2.new(1, -90, 0.5, -10),
					Size = UDim2.fromOffset(52, 20),
					TextXAlignment = Enum.TextXAlignment.Right,
					AutomaticSize = Enum.AutomaticSize.None,
				}
				else nil,
			New "Frame" {
				Name = "Selection",
				BorderSizePixel = 0,
				Size = UDim2.fromOffset(15, 15),
				Position = UDim2.new(1, -28, 0.5, -8),
				BackgroundColor3 = colors.Brand,
				BackgroundTransparency = Computed(function(use)
					return if use(selected) then 0 else 1
				end),
				[Children] = {
					Corner { Radius = 8 },
					New "UIStroke" {
						Color = accent,
						Thickness = 1,
						Transparency = Computed(function(use)
							return if use(selected) then 1 else 0
						end),
					},
					Container {
						Name = "Check",
						Visible = selected,
						Size = UDim2.fromOffset(15, 15),
						[Children] = {
							Panel.line(3, 8, 5, 2, 45, colors.TextBranded),
							Panel.line(5, 7, 8, 2, -45, colors.TextBranded),
						},
					},
				},
			},
		},
	}
end

return function(props)
	local rows = {}
	for index, folder in props.Folders do
		rows[index] = option(index, folder, props)
	end

	local hovered = Value(false)
	return Container {
		Name = "Project folders",
		LayoutOrder = 2,
		Size = UDim2.fromScale(1, 0),
		[Children] = {
			List { Spacing = 8 },
			Container {
				LayoutOrder = 1,
				Size = UDim2.new(1, 0, 0, 28),
				[Children] = {
					Text {
						Text = "Project folder",
						Font = Theme.Fonts.Medium,
						TextSize = 15,
						Size = UDim2.new(1, -76, 1, 0),
						AutomaticSize = Enum.AutomaticSize.None,
					},
					New "TextButton" {
						Name = "Refresh",
						Text = "Refresh",
						FontFace = Theme.Fonts.Medium,
						TextSize = 14,
						Position = UDim2.new(1, -68, 0, 0),
						Size = UDim2.fromOffset(68, 28),
						BackgroundTransparency = 1,
						AutoButtonColor = false,
						TextXAlignment = Enum.TextXAlignment.Right,
						TextColor3 = Computed(function(use)
							return if use(hovered) then use(colors.Text) else use(colors.Accent)
						end),
						[OnEvent "MouseEnter"] = function()
							hovered:set(true)
						end,
						[OnEvent "MouseLeave"] = function()
							hovered:set(false)
						end,
						[OnEvent "Activated"] = props.Refresh,
					},
				},
			},
			rows,
		},
	}
end
