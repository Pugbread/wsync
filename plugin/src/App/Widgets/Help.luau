local WSync = script:FindFirstAncestor("WSync")
local Fusion = require(WSync.Packages.Fusion)
local manifest = require(WSync.manifest)
local Theme = require(WSync.App.Theme)
local Components = WSync.App.Components
local Widget = require(Components.Plugin.Widget)
local Panel = require(Components.Panel)
local Container = require(Components.Container)
local List = require(Components.List)
local Input = require(Components.Input)

local Children = Fusion.Children

local function section(order, title, text)
	return Container {
		LayoutOrder = order,
		Size = UDim2.fromScale(1, 0),
		[Children] = {
			List { Spacing = 5 },
			Panel.paragraph(title, 1, { Font = Theme.Fonts.Medium, Color = Theme.Colors.Text, Size = 16 }),
			Panel.paragraph(text, 2, { RichText = true }),
		},
	}
end

return function(props): DockWidgetPluginGui
	return Widget {
		Name = "WSync - Help",
		OverrideEnabled = true,
		MinimumSize = Vector2.new(280, 250),
		FloatingSize = Vector2.new(364, 476),
		Closed = props.Closed,
		[Children] = Panel.inspector({
			Panel.paragraph("Sync a place", 1, { Font = Theme.Fonts.Bold, Color = Theme.Colors.Text, Size = 20 }),
			section(
				2,
				"Set up your folders",
				"In the WSync desktop app, open <b>Settings → Project folders</b>. Choose <b>Add folder</b> for each location you want to use."
			),
			section(
				3,
				"Start a new sync",
				"Open a published place and select <b>Choose folder</b>. Pick a destination and select <b>Create &amp; sync</b>. WSync creates a subfolder for the project."
			),
			section(
				4,
				"Reconnect a project",
				"Select <b>Connect</b> to find a running project, or <b>Open project</b> to start an existing one. WSync uses its registered location."
			),
			section(
				5,
				"Missing a folder?",
				"Check that the folder is available in the desktop app, then select <b>Refresh</b> in the folder list."
			),
			section(6, "Terminal", "Run this command for the built-in documentation."),
			Input {
				LayoutOrder = 7,
				Text = "wsync doc",
				TextEditable = false,
				ClearTextOnFocus = false,
				Font = Theme.Fonts.Mono,
				Color = Theme.Colors.Accent,
				Size = UDim2.new(1, 0, 0, 22),
			},
			Panel.paragraph("WSync v" .. manifest.package.version, 8, { Size = Theme.TextSize.Caption }),
		}),
	}
end
