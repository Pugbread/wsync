local StudioService = game:GetService("StudioService")
local WSync = script:FindFirstAncestor("WSync")
local Fusion = require(WSync.Packages.Fusion)
local Theme = require(WSync.App.Theme)
local Components = WSync.App.Components
local Widget = require(Components.Plugin.Widget)
local Container = require(Components.Container)
local Panel = require(Components.Panel)
local Image = require(Components.Image)
local Text = require(Components.Text)
local List = require(Components.List)

local Children, Computed = Fusion.Children, Fusion.Computed

return function(props): DockWidgetPluginGui
	local core = props.App.core
	local function field(key)
		return Computed(function(use)
			return tostring(use(props.Project)[key] or "Any")
		end)
	end

	local places = Computed(function(use)
		local ids = use(props.Project).placeIds or {}
		return if #ids > 0 then table.concat(ids, ", ") else "Any"
	end)
	local roots = Computed(function(use)
		use(props.Project)
		local rows = {}
		for index, instance in core.rootInstances do
			local icon = StudioService:GetClassIcon(instance.ClassName)
			rows[index] = Container {
				Name = instance.Name,
				LayoutOrder = index,
				Size = UDim2.new(1, 0, 0, 24),
				[Children] = {
					Fusion.Hydrate(Image { Position = UDim2.fromOffset(0, 4), Size = UDim2.fromOffset(16, 16) })(icon),
					Text {
						Position = UDim2.fromOffset(26, 0),
						Size = UDim2.new(1, -26, 0, 24),
						Text = instance.Name,
						TextWrapped = true,
						TextSize = 15,
						AutomaticSize = Enum.AutomaticSize.Y,
					},
				},
			}
		end
		return rows
	end, Fusion.cleanup)

	return Widget {
		Name = "WSync - Project",
		OverrideEnabled = true,
		MinimumSize = Vector2.new(280, 250),
		FloatingSize = Vector2.new(348, 428),
		Closed = props.Closed,
		[Children] = Panel.inspector({
			Panel.intro("Project details", field("name"), Theme.Colors.Accent),
			Panel.details({
				{ "Game ID", field("gameId") },
				{ "Place IDs", places },
				{ "Server", field("version") },
				{ "Host", tostring(props.App.host) },
				{ "Port", tostring(props.App.port) },
			}, 2),
			Panel.paragraph("Synced roots", 3, { Font = Theme.Fonts.Medium, Color = Theme.Colors.Text }),
			Container {
				LayoutOrder = 4,
				Size = UDim2.fromScale(1, 0),
				[Children] = { List { Spacing = 4 }, roots },
			},
		}),
	}
end
