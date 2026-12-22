local UserInputService = game:GetService("UserInputService")
local WSync = script:FindFirstAncestor("WSync")
local Fusion = require(WSync.Packages.Fusion)
local Config = require(WSync.Config)
local Place = require(WSync.Place)
local Policy = require(WSync.Discovery.Policy)
local Theme = require(WSync.App.Theme)
local Panel = require(WSync.App.Components.Panel)
local FolderPicker = require(WSync.App.Components.FolderPicker)

local Value, Computed, peek = Fusion.Value, Fusion.Computed, Fusion.peek
local colors = Theme.Colors
local indicators = {
	neutral = colors.TextDimmed,
	accent = colors.Accent,
	green = colors.Success,
	amber = colors.Warning,
	red = colors.Error,
}

-- Space below the header for two full folder rows, the footer, and
-- optionally the hint and place title. More folders can always scroll.
local WITH_HINT = 256
local WITH_TITLE = 316

return function(props): Frame
	local app = props.App
	local configPulse = Value(0)
	local pageHeight = Value(app.pageHost.AbsoluteSize.Y)
	local function repulse()
		configPulse:set(peek(configPulse) + 1)
	end

	local connections = {
		app.pageHost:GetPropertyChangedSignal("AbsoluteSize"):Connect(function()
			pageHeight:set(app.pageHost.AbsoluteSize.Y)
		end),
		Config:onChanged("AutoDiscover", repulse),
		Config:onChanged("Host", repulse),
		Config:onChanged("Port", repulse),
		UserInputService.InputBegan:Connect(function(input)
			if input.KeyCode == Enum.KeyCode.Escape and peek(app.flow).name == "create-confirm" then
				app:flowBack()
			end
		end),
	}

	local descriptor = Computed(function(use)
		use(configPulse)
		return Policy.describe(use(app.flow), {
			placeName = Place.Name,
			autoDiscover = Config:get("AutoDiscover") == true,
			host = tostring(Config:get("Host")),
			port = tonumber(Config:get("Port")) or Config:getDefault("Port"),
		})
	end)

	-- Keep the same option instances while the selection changes. Only a
	-- new scan replaces the list, so clicking a row preserves scroll/focus.
	local selected = Computed(function(use)
		return use(app.flow).folderId
	end)
	local pickerGeneration = Computed(function(use)
		local state = use(app.flow)
		return if state.name == "create-confirm" and state.folders then state.generation else nil
	end)
	local picker = Computed(function(use)
		local generation = use(pickerGeneration)
		if not generation then
			return nil
		end
		return FolderPicker {
			Folders = peek(app.flow).folders,
			Selected = selected,
			Choose = function(id)
				app:dispatch({ kind = "select-folder", generation = generation, folderId = id })
			end,
			Refresh = function()
				app:dispatch({ kind = "refresh" })
			end,
		}
	end, Fusion.cleanup)

	local canSubmit = Computed(function(use)
		return not use(pickerGeneration) or use(selected) ~= nil
	end)
	local label = Computed(function(use)
		return use(descriptor).action
	end)
	local actions = Computed(function(use)
		local action = use(label)
		if not action then
			return nil
		end
		local back = peek(descriptor).back
		local buttons = {}
		if back then
			table.insert(buttons, {
				Name = "Back",
				Text = "Back",
				Share = 1 / 3,
				Activated = function()
					app:flowBack()
				end,
			})
		end
		table.insert(buttons, {
			Name = "Continue",
			Text = action,
			Primary = action ~= "Cancel",
			Enabled = canSubmit,
			Share = if back then 2 / 3 else 1,
			Activated = function()
				app:flowAction()
			end,
		})
		return Panel.actions(buttons)
	end, Fusion.cleanup)

	-- Keep the choices in view even if the place title would fill a
	-- short dock. The preceding step always shows the complete place name.
	local intro = Panel.intro(
		Computed(function(use)
			return use(descriptor).label
		end),
		if Place.Name ~= "" then Place.Name else "Untitled place",
		Computed(function(use)
			return use(indicators[use(descriptor).dot])
		end)
	)
	Fusion.Hydrate(intro) {
		Visible = Computed(function(use)
			return not use(pickerGeneration) or use(pageHeight) >= WITH_TITLE
		end),
	}

	local page = Panel.page({
		intro,
		picker,
		Panel.paragraph(
			Computed(function(use)
				return use(descriptor).status
			end),
			3,
			{
				Visible = Computed(function(use)
					return not use(pickerGeneration) or not use(canSubmit) or use(pageHeight) >= WITH_HINT
				end),
				Size = Computed(function(use)
					return if use(pickerGeneration) then Theme.TextSize.Small else Theme.TextSize.Medium
				end),
			}
		),
	}, actions, connections)
	page.Name = "Connection"
	return page
end
