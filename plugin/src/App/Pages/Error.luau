local WSync = script:FindFirstAncestor("WSync")
local Place = require(WSync.Place)
local Theme = require(WSync.App.Theme)
local Panel = require(WSync.App.Components.Panel)

return function(props): Frame
	local page = Panel.page(
		{
			Panel.intro(
				"Couldn’t connect",
				if Place.Name ~= "" then Place.Name else "Untitled place",
				Theme.Colors.Error
			),
			Panel.paragraph(props.Message, 2),
		},
		Panel.actions({
			{
				Name = "Back",
				Text = "Back",
				Share = 1 / 3,
				Activated = function()
					props.App:home()
				end,
			},
			{
				Name = "Retry",
				Text = "Try again",
				Primary = true,
				Share = 2 / 3,
				Activated = function()
					props.App:connect()
				end,
			},
		})
	)
	page.Name = "ConnectionError"
	return page
end
