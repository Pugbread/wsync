-- The main widget has a persistent header and a fixed action row. Only the
-- middle scrolls, so a small dock never hides the action behind the content.
local WSync = script:FindFirstAncestor("WSync")
local App = WSync.App
local Components = App.Components
local Fusion = require(WSync.Packages.Fusion)
local Assets = require(App.Assets)
local Theme = require(App.Theme)
local List = require(Components.List)
local Text = require(Components.Text)
local TextButton = require(Components.TextButton)
local Corner = require(Components.Corner)
local Padding = require(Components.Padding)
local Container = require(Components.Container)
local Box = require(Components.Box)
local ScrollingContainer = require(Components.ScrollingContainer)

local New, Value, Computed = Fusion.New, Fusion.Value, Fusion.Computed
local Children, OnEvent, Cleanup = Fusion.Children, Fusion.OnEvent, Fusion.Cleanup
local colors, fonts = Theme.Colors, Theme.Fonts
local Panel = {}
local HEADER = 50
local FOOTER = 68
local INSET = Theme.WidgetPadding

function Panel.line(x, y, width, height, angle, color)
	return New "Frame" {
		Name = "Stroke",
		Size = UDim2.fromOffset(width, height),
		Position = UDim2.fromOffset(x, y),
		Rotation = angle,
		BorderSizePixel = 0,
		BackgroundColor3 = color,
		[Children] = Corner { Radius = 1 },
	}
end

local function headerAction(name, icon, index, widget, onClick)
	local hovered = Value(false)
	return New "ImageButton" {
		Name = name,
		Size = UDim2.fromOffset(40, 40),
		AnchorPoint = Vector2.new(1, 0.5),
		Position = UDim2.new(1, -6 - 40 * index, 0.5, 0),
		BackgroundColor3 = colors.Hover,
		BackgroundTransparency = Computed(function(use)
			return if use(hovered) or use(widget) ~= nil then 0 else 1
		end),
		BorderSizePixel = 0,
		AutoButtonColor = false,
		Image = "",
		[OnEvent "MouseEnter"] = function()
			hovered:set(true)
		end,
		[OnEvent "MouseLeave"] = function()
			hovered:set(false)
		end,
		[OnEvent "Activated"] = onClick,
		[Children] = {
			Corner {},
			New "ImageLabel" {
				Name = name,
				Size = UDim2.fromOffset(18, 18),
				Position = UDim2.fromOffset(11, 11),
				BackgroundTransparency = 1,
				Image = icon,
				ImageColor3 = Computed(function(use)
					return if use(widget) ~= nil then use(colors.Accent) else use(colors.TextDimmed)
				end),
			},
		},
	}
end

function Panel.shell(app, pageHost)
	return New "Frame" {
		Name = "WSync",
		Size = UDim2.fromScale(1, 1),
		BorderSizePixel = 0,
		BackgroundTransparency = 1,
		[Children] = {
			Container {
				Name = "Header",
				Size = UDim2.new(1, 0, 0, HEADER),
				AutomaticSize = Enum.AutomaticSize.None,
				[Children] = {
					-- Two opposing arrows, drawn at native size without an asset fetch.
					Container {
						Name = "Sync mark",
						Position = UDim2.fromOffset(INSET, 15),
						Size = UDim2.fromOffset(21, 20),
						[Children] = {
							Panel.line(1, 5, 17, 2, 0, colors.Accent),
							Panel.line(12, 3, 7, 2, 45, colors.Accent),
							Panel.line(12, 7, 7, 2, -45, colors.Accent),
							Panel.line(3, 13, 17, 2, 0, colors.Accent),
							Panel.line(2, 11, 7, 2, -45, colors.Accent),
							Panel.line(2, 15, 7, 2, 45, colors.Accent),
						},
					},
					Text {
						Name = "Wordmark",
						Text = "WSync",
						Position = UDim2.fromOffset(INSET + 29, 0),
						Size = UDim2.fromOffset(100, HEADER),
						AutomaticSize = Enum.AutomaticSize.None,
						Font = fonts.Bold,
						TextSize = 17,
					},
					headerAction("Help", Assets.Icons.Help, 1, app.helpWidget, function()
						app:help()
					end),
					headerAction("Settings", Assets.Icons.Settings, 0, app.settingsWidget, function()
						app:settings()
					end),
					New "Frame" {
						Size = UDim2.new(1, 0, 0, 1),
						Position = UDim2.fromOffset(0, HEADER - 1),
						BackgroundColor3 = colors.Border,
						BorderSizePixel = 0,
					},
				},
			},
			pageHost,
		},
	}
end

function Panel.host()
	return Container {
		Name = "Pages",
		Position = UDim2.fromOffset(0, HEADER),
		Size = UDim2.new(1, 0, 1, -HEADER),
		AutomaticSize = Enum.AutomaticSize.None,
		ClipsDescendants = true,
	}
end

function Panel.paragraph(text, order, options)
	options = options or {}
	return Text {
		LayoutOrder = order,
		Name = options.Name or "Description",
		Size = UDim2.fromScale(1, 0),
		AutomaticSize = Enum.AutomaticSize.Y,
		Font = options.Font or fonts.Regular,
		Text = text,
		TextSize = options.Size or Theme.TextSize.Medium,
		TextWrapped = true,
		LineHeight = 1.12,
		Color = options.Color or colors.TextDimmed,
		RichText = options.RichText == true,
		Visible = if options.Visible == nil then true else options.Visible,
	}
end

function Panel.intro(status, title, color)
	return Container {
		Name = "Place",
		LayoutOrder = 1,
		Size = UDim2.fromScale(1, 0),
		[Children] = {
			List { Spacing = 6 },
			Container {
				Name = "Status",
				LayoutOrder = 1,
				Size = UDim2.new(1, 0, 0, 18),
				[Children] = {
					New "Frame" {
						Size = UDim2.fromOffset(7, 7),
						Position = UDim2.fromOffset(0, 6),
						BackgroundColor3 = color,
						BorderSizePixel = 0,
						[Children] = Corner { Radius = 4 },
					},
					Text {
						Name = "State",
						Position = UDim2.fromOffset(15, 0),
						Size = UDim2.new(1, -15, 0, 18),
						AutomaticSize = Enum.AutomaticSize.None,
						Font = fonts.Medium,
						TextSize = 14,
						Text = status,
						Color = color,
						TextTruncate = Enum.TextTruncate.AtEnd,
					},
				},
			},
			Panel.paragraph(title, 2, { Name = "Title", Size = 20, Font = fonts.Bold, Color = colors.Text }),
		},
	}
end

function Panel.scroll(body, footerHeight)
	return ScrollingContainer {
		Name = "Content",
		ScrollBar = true,
		Active = true,
		Size = UDim2.new(1, 0, 1, -(footerHeight or 0)),
		ScrollingDirection = Enum.ScrollingDirection.Y,
		[Children] = Container {
			Position = UDim2.fromOffset(INSET, 0),
			Size = UDim2.new(1, -INSET * 2, 0, 0),
			[Children] = {
				-- The fixed footer already leaves 12px above its buttons.
				Padding { Top = 16, Bottom = if footerHeight and footerHeight > 0 then 2 else 12 },
				List { Spacing = 12 },
				body,
			},
		},
	}
end

-- Each button occupies an explicit share of the width. A changing label
-- never changes the hit area or pushes a sibling out of a narrow dock.
function Panel.actions(items)
	local buttons = {}
	local offset = 0
	local gap = 8
	for i, item in items do
		local share = item.Share or 1 / #items
		local width = UDim2.new(share, math.round(gap * share) - gap, 1, 0)
		local pos = UDim2.new(offset, math.round(gap * offset), 0, 0)
		table.insert(
			buttons,
			TextButton {
				Name = item.Name or "Action" .. i,
				Text = item.Text,
				Size = width,
				Position = pos,
				Solid = item.Primary or item.Destructive,
				SolidColor = if item.Destructive then colors.DangerFill else nil,
				Enabled = item.Enabled,
				TextTruncate = Enum.TextTruncate.AtEnd,
				Activated = item.Activated,
			}
		)
		offset += share
	end
	return Container {
		Name = "Actions",
		Size = UDim2.new(1, -2 * INSET, 0, 40),
		AutomaticSize = Enum.AutomaticSize.None,
		AnchorPoint = Vector2.new(0, 1),
		Position = UDim2.new(0, INSET, 1, -16),
		[Children] = buttons,
	}
end

function Panel.page(body, actions, cleanup)
	return New "Frame" {
		Name = "Page",
		Size = UDim2.fromScale(1, 1),
		BackgroundTransparency = 1,
		[Cleanup] = cleanup or {},
		[Children] = {
			Panel.scroll(body, if actions then FOOTER else 0),
			actions,
		},
	}
end

-- Shared, wrapping rows for live sync information and the project inspector.
function Panel.details(fields, order)
	local height = Theme.CompSizeY.Small
	local rows = {}
	for i, field in fields do
		rows[i] = Container {
			Name = field[1],
			LayoutOrder = i,
			Size = UDim2.new(1, 0, 0, height),
			[Children] = {
				if i > 1
					then New "Frame" {
						Size = UDim2.new(1, 0, 0, 1),
						BorderSizePixel = 0,
						BackgroundColor3 = colors.Border,
					}
					else nil,
				Text {
					Name = "Key",
					Text = field[1],
					TextSize = 14,
					Color = colors.TextDimmed,
					Size = UDim2.fromOffset(84, height),
					AutomaticSize = Enum.AutomaticSize.None,
				},
				Text {
					Name = "Value",
					Text = field[2],
					TextSize = 14,
					Font = fonts.Medium,
					Position = UDim2.fromOffset(88, 0),
					Size = UDim2.new(1, -88, 0, height),
					TextXAlignment = Enum.TextXAlignment.Right,
					TextWrapped = true,
					AutomaticSize = Enum.AutomaticSize.Y,
					[Children] = Padding { Vertical = 4 },
				},
			},
		}
	end
	return Box {
		Name = "Details",
		LayoutOrder = order,
		Size = UDim2.fromScale(1, 0),
		[Children] = { Padding { Horizontal = 12 }, List { Spacing = 0 }, rows },
	}
end

function Panel.inspector(body)
	return New "Frame" {
		Size = UDim2.fromScale(1, 1),
		BackgroundTransparency = 1,
		BorderSizePixel = 0,
		[Children] = Panel.scroll(body),
	}
end

return Panel
