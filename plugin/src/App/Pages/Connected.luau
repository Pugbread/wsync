local WSync = script:FindFirstAncestor("WSync")
local Fusion = require(WSync.Packages.Fusion)
local SyncScope = require(WSync.SyncScope)
local Theme = require(WSync.App.Theme)
local Project = require(WSync.App.Widgets.Project)
local Panel = require(WSync.App.Components.Panel)

local Value, Observer, Computed, peek = Fusion.Value, Fusion.Observer, Fusion.Computed, Fusion.peek
local colors = Theme.Colors

-- Refresh only when the displayed age changes. A new sync resets the timer
-- immediately, even after the page has been open for hours.
local function elapsed(seconds)
	if seconds < 2 then
		return "Just now", 2 - seconds
	elseif seconds < 60 then
		return seconds .. "s ago", 1
	elseif seconds < 3600 then
		return seconds // 60 .. "m ago", 60 - seconds % 60
	elseif seconds < 86400 then
		return seconds // 3600 .. "h ago", 3600 - seconds % 3600
	end
	return seconds // 86400 .. "d ago", 86400 - seconds % 86400
end

return function(props): Frame
	local app = props.App
	local rojo = SyncScope.isRojo()
	local age = Value("Just now")
	local timer
	local function tickAge()
		local text, delay = elapsed(math.max(0, os.time() - peek(app.lastSync)))
		age:set(text)
		timer = task.delay(delay, tickAge)
	end
	tickAge()
	local stopWatching = Observer(app.lastSync):onChange(function()
		task.cancel(timer)
		tickAge()
	end)

	local projectWidget = Value(nil)
	local function closeDetails()
		local widget = peek(projectWidget)
		if widget then
			projectWidget:set(nil)
			widget:Destroy()
		end
	end
	local function toggleDetails()
		if peek(projectWidget) then
			closeDetails()
		else
			projectWidget:set(Project { App = app, Project = props.Project, Closed = closeDetails })
		end
	end

	local problem = app.transportStatus
	local review = app.diskReview
	local direction = Computed(function(use)
		local kind = use(app.lastSyncKind)
		if rojo or kind == "Server" then
			return "Disk → Studio"
		elseif kind == "Client" then
			return "Studio → disk"
		end
		return "Two-way"
	end)

	return Panel.page(
		{
			Panel.intro(
				Computed(function(use)
					if use(problem) then
						return if use(problem) == "Connection lost" then "Connection lost" else "Reconnecting"
					end
					return if rojo then "Connected · Rojo" else "Connected"
				end),
				Computed(function(use)
					return use(props.Project).name
				end),
				Computed(function(use)
					return if use(problem) then use(colors.Warning) else use(colors.Success)
				end)
			),
			Panel.paragraph(
				Computed(function(use)
					return use(problem) or ""
				end),
				2,
				{
					Visible = Computed(function(use)
						return use(problem) ~= nil and use(problem) ~= "Connection lost"
					end),
					Color = colors.Warning,
				}
			),
			Panel.paragraph("One-way sync. Edit the files on disk. Studio changes won’t sync back.", 3, {
				Visible = rojo,
				Color = colors.Warning,
				Size = Theme.TextSize.Small,
			}),
			Panel.paragraph(
				Computed(function(use)
					return use(review) or ""
				end),
				4,
				{
					Visible = Computed(function(use)
						return use(review) ~= nil
					end),
					Color = colors.Warning,
				}
			),
			Panel.details({
				{ "Last sync", age },
				{ "Direction", direction },
				{ "Address", tostring(app.host) .. ":" .. tostring(app.port) },
			}, 5),
		},
		Panel.actions({
			{
				Name = "Details",
				Text = Computed(function(use)
					return if use(projectWidget) then "Close details" else "Project details"
				end),
				Activated = toggleDetails,
			},
			{
				Name = "Disconnect",
				Text = "Disconnect",
				Destructive = true,
				Activated = function()
					app:disconnect()
					app:home()
				end,
			},
		}),
		{
			closeDetails,
			stopWatching,
			function()
				task.cancel(timer)
			end,
		}
	)
end
