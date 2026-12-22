local WSync = script:FindFirstAncestor("WSync")
local Components = WSync.App.Components
local Fusion = require(WSync.Packages.Fusion)
local Config = require(WSync.Config)
local Theme = require(WSync.App.Theme)
local Widget = require(Components.Plugin.Widget)
local Panel = require(Components.Panel)
local Box = require(Components.Box)
local Container = require(Components.Container)
local List = require(Components.List)
local Text = require(Components.Text)
local TextButton = require(Components.TextButton)
local Padding = require(Components.Padding)
local Input = require(Components.Input)
local Checkbox = require(Components.Checkbox)
local OptionSelector = require(Components.OptionSelector)
local filterHost = require(Components.Util.filterHost)
local filterPort = require(Components.Util.filterPort)

local Children, Value, Computed, peek = Fusion.Children, Fusion.Value, Fusion.Computed, Fusion.peek
local colors = Theme.Colors
local scopes = { "Global", "Game", "Place" }
local levels = { "Off", "Error", "Warn", "Info", "Debug", "Trace" }

local function heading(text, order)
	return Panel.paragraph(text, order, { Color = colors.Text, Font = Theme.Fonts.Medium, Size = 16 })
end

local function entry(order, title, description, control, width)
	return Container {
		Name = title,
		LayoutOrder = order,
		Size = UDim2.fromScale(1, 0),
		[Children] = {
			List { Spacing = 4 },
			Container {
				LayoutOrder = 1,
				Size = UDim2.new(1, 0, 0, 34),
				AutomaticSize = Enum.AutomaticSize.None,
				[Children] = {
					Text {
						Text = title,
						Font = Theme.Fonts.Medium,
						TextSize = 15,
						Size = UDim2.new(1, -width - 8, 1, 0),
						AutomaticSize = Enum.AutomaticSize.None,
					},
					Fusion.Hydrate(control) {
						AnchorPoint = Vector2.new(1, 0.5),
						Position = UDim2.fromScale(1, 0.5),
					},
				},
			},
			if description then Panel.paragraph(description, 2, { Size = 14 }) else nil,
		},
	}
end

return function(props): DockWidgetPluginGui
	local scope = Value("Global")
	local bindings = {}

	local function read(key)
		local level = peek(scope)
		local saved = Config:get(key, level, true)
		if saved == nil then
			saved = if level == "Global" then Config:getDefault(key) else Config:get(key, level)
		end
		return if key == "Port" then tostring(saved) else saved
	end

	local function update()
		for key, value in bindings do
			value:set(read(key))
		end
	end

	local function bind(key)
		local value = Value(read(key))
		bindings[key] = value
		local function commit(nextValue)
			Config:set(key, nextValue, peek(scope))
			value:set(read(key))
		end
		return value, commit
	end

	local function toggle(order, key, label, description)
		local value, commit = bind(key)
		return entry(
			order,
			label,
			description,
			Checkbox {
				Name = key,
				Value = value,
				Changed = commit,
			},
			Theme.CompSizeY.Medium
		)
	end

	local function input(order, key, width, filter)
		local value, commit = bind(key)
		local focused = Value(false)
		local invalid = Value(false)
		local box = Box {
			Name = key,
			Size = UDim2.fromOffset(width, 34),
			AutomaticSize = Enum.AutomaticSize.None,
			BorderColor = Computed(function(use)
				if use(invalid) then
					return use(colors.Error)
				end
				return if use(focused) then use(colors.Accent) else use(colors.Border)
			end),
			[Children] = Input {
				Size = UDim2.fromScale(1, 1),
				Text = value,
				TextSize = 15,
				ClearTextOnFocus = false,
				PlaceholderText = tostring(Config:getDefault(key)),
				Started = function()
					focused:set(true)
				end,
				Changed = function(text)
					if peek(focused) then
						invalid:set(false)
						value:set(filter(text))
					end
				end,
				Finished = function(text)
					focused:set(false)
					text = filter(text)
					if key == "Port" and text ~= "" and (tonumber(text) < 1 or tonumber(text) > 65535) then
						invalid:set(true)
						value:set(read(key))
						return
					end
					invalid:set(false)
					commit(if text == "" then Config:getDefault(key) else text)
				end,
				[Children] = Padding { Horizontal = 8 },
			},
		}
		local note = if key == "Port"
			then Computed(function(use)
				use(scope)
				return if use(invalid)
					then "Use a port from 1 to 65535. The previous port is still active."
					else "WSync checks this address first."
			end)
			else nil
		return entry(order, key, note, box, width)
	end

	local logLevel, setLogLevel = bind("LogLevel")
	local choices = {}
	for i, level in levels do
		local column = (i - 1) % 3
		choices[i] = TextButton {
			Name = level,
			Text = level,
			Size = UDim2.new(1 / 3, -4, 0, 32),
			Position = UDim2.new(column / 3, column * 2, 0, ((i - 1) // 3) * 38),
			Solid = Computed(function(use)
				return use(logLevel) == level
			end),
			Activated = function()
				setLogLevel(level)
			end,
		}
	end

	return Widget {
		Name = "WSync - Settings",
		OverrideEnabled = true,
		MinimumSize = Vector2.new(300, 300),
		FloatingSize = Vector2.new(354, 508),
		Closed = props.Closed,
		[Children] = Panel.inspector({
			heading("Project folders", 1),
			Panel.paragraph(
				"Add folders and set the default in the WSync desktop app under Settings → Project folders.",
				2,
				{ Size = 14 }
			),
			heading("Apply settings to", 3),
			OptionSelector {
				LayoutOrder = 4,
				Options = scopes,
				Size = UDim2.new(1, 0, 0, 36),
				Selected = function(level)
					scope:set(level)
					update()
				end,
			},
			toggle(
				5,
				"AutoDiscover",
				"Find local projects",
				"Search ports 7978–7990 for this place after checking the address below."
			),
			input(6, "Host", 176, filterHost),
			input(7, "Port", 96, filterPort),
			toggle(8, "Https", "Use HTTPS", "Use a secure connection for the address above."),
			heading("Output log level", 9),
			Container {
				LayoutOrder = 10,
				Size = UDim2.new(1, 0, 0, 70),
				AutomaticSize = Enum.AutomaticSize.None,
				[Children] = choices,
			},
			TextButton {
				LayoutOrder = 11,
				Size = UDim2.new(1, 0, 0, 40),
				Text = Computed(function(use)
					return "Reset " .. string.lower(use(scope)) .. " settings"
				end),
				Activated = function()
					Config:restoreDefaults(peek(scope))
					update()
				end,
			},
		}),
	}
end
