local WSync = script:FindFirstAncestor("WSync")
local Theme = require(WSync.App.Theme)
local Panel = require(WSync.App.Components.Panel)

return function(props): Frame
	local actions = {}
	for i = #props.Options, 1, -1 do
		local choice = props.Options[i]
		table.insert(actions, {
			Name = choice,
			Text = if choice == "Diff" then "Changes" else choice,
			Primary = i == 1,
			Activated = function()
				props.Signal:Fire(choice)
			end,
		})
	end
	return Panel.page({
		Panel.intro(
			"Review needed",
			if props.Options[1] == "Accept" then "Apply changes?" else "Continue syncing?",
			Theme.Colors.Warning
		),
		Panel.paragraph(props.Message, 2, { RichText = true, Color = Theme.Colors.Text }),
	}, Panel.actions(actions))
end
