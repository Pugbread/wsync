local WSync = script:FindFirstAncestor("WSync")
local Place = require(WSync.Place)
local Theme = require(WSync.App.Theme)
local Panel = require(WSync.App.Components.Panel)

return function(props): Frame
	local app = props.App
	return Panel.page(
		{
			Panel.intro(
				if props.Cancel then "Review needed" else "Connecting",
				if Place.Name ~= "" then Place.Name else "Untitled place",
				if props.Cancel then Theme.Colors.Warning else Theme.Colors.Accent
			),
			Panel.paragraph(props.Message or "Checking project files and preparing the first sync…", 2),
		},
		Panel.actions({
			{
				Name = "Cancel",
				Text = "Cancel",
				Activated = function()
					if props.Cancel then
						props.Cancel()
					else
						app:disconnect(true)
						app:home()
					end
				end,
			},
		})
	)
end
