local WSync = script:FindFirstAncestor("WSync")
local Theme = require(WSync.App.Theme)
local Panel = require(WSync.App.Components.Panel)

return function(): Frame
	return Panel.page({
		Panel.intro("Playtest", "Sync paused", Theme.Colors.Warning),
		Panel.paragraph("Return to edit mode to use WSync.", 2),
	})
end
