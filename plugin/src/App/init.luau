local RunService = game:GetService("RunService")

local plugin = script:FindFirstAncestorWhichIsA("Plugin")

local WSync = script:FindFirstAncestor("WSync")
local Packages = WSync.Packages
local Helpers = WSync.Helpers

local Components = script.Components
local Widgets = script.Widgets
local Pages = script.Pages

local Fusion = require(Packages.Fusion)
local Signal = require(Packages.Signal)

local Config = require(WSync.Config)
local Types = require(WSync.Types)
local Log = require(WSync.Log)
local Core = require(WSync.Core)
local Discovery = require(WSync.Discovery)
local Policy = require(WSync.Discovery.Policy)
local describeChanges = require(Helpers.describeChanges)

local Assets = require(script.Assets)
local Loader = require(script.Loader)

local Toolbar = require(Components.Plugin.Toolbar)
local ToolbarButton = require(Components.Plugin.ToolbarButton)
local Widget = require(Components.Plugin.Widget)
local Panel = require(Components.Panel)

local NotConnected = require(Pages.NotConnected)
local Connecting = require(Pages.Connecting)
local Connected = require(Pages.Connected)
local Unavailable = require(Pages.Unavailable)
local Prompt = require(Pages.Prompt)
local Error = require(Pages.Error)

local Settings = require(Widgets.Settings)
local Help = require(Widgets.Help)
local Diff = require(Widgets.Diff)

local Value = Fusion.Value
local OnEvent = Fusion.OnEvent
local OnChange = Fusion.OnChange
local Observer = Fusion.Observer
local Children = Fusion.Children
local peek = Fusion.peek

local RECONNECT_INTERVAL = 5

local App = {}
App.__index = App

function App.new()
	Loader.load()

	local self = setmetatable({}, App)

	self.core = nil
	self.lastUpdate = os.clock()
	self.onCanceled = Signal.new()

	-- The address discovery resolved for the current/last connection —
	-- displayed while connected and handed to Core; the Settings values are
	-- only ever read as scan candidates (Design §9.4 as amended)
	self.host = Config:get("Host")
	self.port = Config:get("Port")
	-- Bumped on every connect/disconnect; stale async flows (pending
	-- connects) check it and abort
	self.connectGeneration = 0
	-- Debounces the status card's action button (a double-click must not
	-- start a scan and immediately cancel it)
	self.lastFlowAction = 0

	self.lastSync = Value(os.time())
	self.lastSyncKind = Value("Unknown")
	self.transportStatus = Value(nil)
	-- The passive disk-review line on the Connected page (Design §7.0, code
	-- scope): the indicator string, or nil when nothing awaits review
	self.diskReview = Value(nil)
	-- The connection state machine driving the Not Connected status card
	-- (Design §9.2 as amended; pure transitions in Discovery.Policy)
	self.flow = Value(Policy.initialState())

	self.icon = Value(Assets.WSync.Logo)
	self.pageHost = Panel.host()

	self.settingsWidget = Value(nil)
	self.helpWidget = Value(nil)
	self.diffWidget = Value(nil)

	local isOpen = Value(false)

	local toolbarButton = ToolbarButton {
		Toolbar = Toolbar {
			Name = "WSync",
		},
		Name = "WSync",
		ToolTip = "Open WSync UI",
		Image = self.icon,
		[OnEvent "Click"] = function()
			isOpen:set(not peek(isOpen))
		end,
	}

	Widget {
		Name = "WSync",
		MinimumSize = Vector2.new(280, 280),
		FloatingSize = Vector2.new(334, 374),
		Enabled = isOpen,
		[OnChange "Enabled"] = function(isEnabled)
			isOpen:set(isEnabled)
		end,
		[Children] = Panel.shell(self, self.pageHost),
	}

	plugin.Unloading:Connect(Observer(isOpen):onChange(function()
		toolbarButton:SetActive(peek(isOpen))
	end))

	toolbarButton:SetActive(peek(isOpen))

	if RunService:IsEdit() then
		self:home()

		if Config:get("AutoConnect") then
			self:connect(true)
		end
	else
		self:setPage(Unavailable())
	end

	return self
end

function App:setIcon(icon: ("Ok" | "Warn" | "Error")?)
	if icon == "Ok" then
		self.icon:set(Assets.WSync.LogoOk)
	elseif icon == "Warn" then
		self.icon:set(Assets.WSync.LogoWarn)
	elseif icon == "Error" then
		self.icon:set(Assets.WSync.LogoError)
	else
		self.icon:set(Assets.WSync.Logo)
	end
end

-- Own one page at a time. Page-scoped subscriptions and timers are
-- released on replacement, independently of the permanent header.
function App:setPage(page: Frame)
	local previous = self.currentPage
	self.currentPage = page
	page.Parent = self.pageHost
	if previous then
		previous:Destroy()
	end
end

function App:home()
	self.lastUpdate = os.clock()

	self:setPage(NotConnected {
		App = self,
	})

	self:setIcon()
end

function App:settings()
	local widget = peek(self.settingsWidget)

	if widget then
		widget:Destroy()
		widget = nil
	else
		widget = Settings {
			Closed = function()
				peek(self.settingsWidget):Destroy()
				self.settingsWidget:set(nil)
			end,
		}
	end

	self.settingsWidget:set(widget)
end

function App:help()
	local widget = peek(self.helpWidget)

	if widget then
		widget:Destroy()
		widget = nil
	else
		widget = Help {
			Closed = function()
				peek(self.helpWidget):Destroy()
				self.helpWidget:set(nil)
			end,
		}
	end

	self.helpWidget:set(widget)
end

function App:diff(changes: Types.Changes?, tree: any?)
	local widget = peek(self.diffWidget)

	if widget then
		widget:Destroy()
		widget = nil
	elseif changes and tree then
		widget = Diff {
			Changes = changes,
			Tree = tree,
			Closed = function()
				peek(self.diffWidget):Destroy()
				self.diffWidget:set(nil)
			end,
		}
	end

	self.diffWidget:set(widget)
end

--- Advance the connection state machine (pure transitions in
--- Discovery.Policy) and run whatever effect the transition asks for. Every
--- async flow re-enters here through completion events tagged with the
--- generation it started under; Policy drops the stale ones.
function App:dispatch(event)
	local current = peek(self.flow)
	local state, effect = Policy.step(current, event)

	if state == current then
		-- Ignored event (wrong state or stale generation)
		return
	end

	self.flow:set(state)

	-- An automatic retry may start while the error panel is still open.
	if effect == "scan" and self.currentPage.Name ~= "Connection" then
		self:home()
	end

	if effect == "scan" then
		self:__runScan(state)
	elseif effect == "connect" then
		self:__beginConnect(state)
	elseif effect == "create" then
		self:__runCreate(state)
	elseif effect == "wait" then
		self:__runWait(state)
	end
end

--- Start discovery — the only connect entry point (AutoConnect on place
--- open, the status card's Connect button, AutoReconnect). A no-op unless
--- the machine is idle. `auto` marks a scan the plugin started by itself: a
--- Rojo-mode daemon it finds is identified, never connected (see Policy).
function App:connect(auto: boolean?)
	self:dispatch({ kind = "start", auto = auto })
end

--- The status card's single dynamic action button.
function App:flowAction()
	local now = os.clock()

	if now - self.lastFlowAction < 0.25 then
		return
	end

	self.lastFlowAction = now

	local name = peek(self.flow).name

	if name == "idle" then
		self:dispatch({ kind = "start" })
	elseif name == "rojo-ready" then
		-- The click that connects to the identified Rojo daemon
		self:dispatch({ kind = "connect" })
	elseif name == "scanning" or name == "waiting-daemon" then
		self:dispatch({ kind = "cancel" })
	elseif name == "found" then
		-- A connect is already underway; tear it down (disconnect resets the
		-- machine back to idle)
		self:disconnect(true)
	elseif name == "create-ready" then
		self:dispatch({ kind = "create" })
	elseif name == "create-confirm" then
		self:dispatch({ kind = "confirm" })
	elseif name == "no-broker" or name == "error" then
		self:dispatch({ kind = "refresh" })
	end
end

--- The confirm step's Back button (Escape does the same).
function App:flowBack()
	self:dispatch({ kind = "back" })
end

--- Probe the candidate list (Settings `Host:Port` first, then the local
--- range); no match falls through to the broker probe and the Create Project
--- offer (explicit two-step confirm, never automatic).
function App:__runScan(state)
	local generation = state.generation

	local function continuing()
		local flow = peek(self.flow)
		return flow.generation == generation and flow.name == "scanning"
	end

	task.spawn(function()
		local match = Discovery.scan(continuing):expect()

		if not continuing() then
			return
		end

		if match then
			-- Connect-stage line (Design §7.0): the scan result, so a stalled
			-- connect is diagnosable from the Output window
			Log.stage(
				`Connect: discovery matched '{match.hello.project or match.hello.name}'`
					.. ` on {match.host}:{match.port}`
			)

			self:dispatch({
				kind = "scan-found",
				generation = generation,
				host = match.host,
				port = match.port,
				project = match.hello.project or match.hello.name,
				rojo = match.hello.scope == "rojo",
			})

			return
		end

		local broker, hint = Discovery.findBroker(continuing):expect()

		if not continuing() then
			return
		end

		if broker then
			local known = Discovery.brokerKnowsGame(broker.hello)

			Log.stage(
				"Connect: discovery found no matching daemon (project broker present"
					.. if known then ", knows this game)" else ")"
			)
			self:dispatch({
				kind = "scan-none-broker",
				generation = generation,
				broker = broker,
				known = known,
				unpublished = game.GameId == 0,
				folders = Discovery.folders(broker.hello),
			})
		else
			Log.stage("Connect: " .. (hint or "No matching daemon or WSync desktop broker on localhost"))
			self:dispatch({ kind = "scan-none-no-broker", generation = generation, message = hint })
		end
	end)
end

--- Hand the resolved address to Core — discovery is over at this point and
--- the existing connect flow (transport selection included) takes it from
--- here unchanged.
function App:__beginConnect(state)
	self.host = state.host
	self.port = state.port

	self.connectGeneration += 1
	self.transportStatus:set(nil)
	self.diskReview:set(nil)

	self:__connectTo(state.host, state.port, self.connectGeneration)
end

--- POST the open place's metadata to the desktop broker (pinned wave-5
--- contract). New projects require confirmation. Existing ones only reopen.
function App:__runCreate(state)
	local generation = state.generation
	local broker = state.broker

	task.spawn(function()
		local ok, result = pcall(function()
			return Discovery.createProject(broker, state.folderId, state.known):expect()
		end)

		if ok then
			self:dispatch({ kind = "create-ok", generation = generation })
		else
			-- Broker unreachable (or refusing) mid-flow: error state with an
			-- explicit retry
			local message = if typeof(result) == "string" then result else nil

			self:dispatch({ kind = "create-error", generation = generation, message = message })
		end
	end)
end

--- Project created — wait for its daemon (bounded retries, cancellable from
--- the page; the re-scan applies the same strict-GameId policy, which the
--- fresh project satisfies since the broker stamps its gameId).
function App:__runWait(state)
	local generation = state.generation

	local function continuing()
		local flow = peek(self.flow)
		return flow.generation == generation and flow.name == "waiting-daemon"
	end

	task.spawn(function()
		local match = Discovery.waitForDaemon(function(attempt, total)
			if continuing() then
				self:dispatch({ kind = "wait-progress", generation = generation, attempt = attempt, total = total })
			end
		end, continuing):expect()

		if not continuing() then
			return
		end

		if match then
			self:dispatch({
				kind = "wait-found",
				generation = generation,
				host = match.host,
				port = match.port,
				project = match.hello.project or match.hello.name,
			})
		else
			self:dispatch({ kind = "wait-exhausted", generation = generation })
		end
	end)
end

function App:__connectTo(host: string, port: number, generation: number)
	local project = Value({})
	local canceled = false
	local loading = true

	self.core = Core.new(host, port)

	task.spawn(function()
		task.wait(0.2)

		if generation == self.connectGeneration and not self:isConnected() and loading then
			self:setPage(Connecting {
				App = self,
			})
		end
	end)

	self.onCanceled:Once(function()
		canceled = true
	end)

	self.core:onPrompt(function(message, changes, tree)
		loading = false

		local signal = Signal.new()
		local result = false

		self:setIcon("Warn")

		-- Prompt user to accept or reject incoming changes
		if changes then
			local options = { "Accept", "Diff", "Cancel" }
			message = describeChanges(changes)

			self:setPage(Prompt {
				App = self,
				Message = message,
				Options = options,
				Signal = signal,
			})

			local choice = signal:Wait()

			while choice == "Diff" do
				self:diff(changes, tree)
				choice = signal:Wait()
			end

			self:diff()

			result = choice == "Accept"
		-- Prompt user whether to continue when server ID differs
		else
			local options = { "Continue", "Cancel" }

			self:setPage(Prompt {
				App = self,
				Message = message,
				Options = options,
				Signal = signal,
			})

			result = signal:Wait() == "Continue"
		end

		if self.core.status == Core.Status.Connected then
			self:setPage(Connected {
				App = self,
				Project = project,
			})

			self:setIcon("Ok")
		end

		return result
	end)

	self.core:onReady(function(projectDetails)
		loading = false
		project:set(projectDetails)

		self.lastSync:set(os.time())

		self.lastSyncKind:set("Initial")

		self:setPage(Connected {
			App = self,
			Project = project,
		})

		self:setIcon("Ok")
	end)

	-- Connect-time divergence routed to the desktop app (Design §7.3 as
	-- amended): a small waiting state on the Connecting page whose Cancel
	-- submits the cancel decision while the connection stays alive. The
	-- resolved event needs no page action — `run` continues into onReady.
	self.core:onDivergence(function(event)
		if event.kind ~= "waiting" then
			return
		end

		loading = false

		self:setIcon("Warn")

		self:setPage(Connecting {
			App = self,
			Message = "Waiting for decision in the WSync app…",
			Cancel = event.cancel,
		})
	end)

	-- Passive disk-review indicator (Design §7.0, code scope): one amber line
	-- on the Connected page; nothing blocks on it and the review itself lives
	-- in the desktop app
	self.core:onDiskReview(function(message)
		self.diskReview:set(message)
	end)

	-- Transport lifecycle (WebSocket reconnect backoff with visible countdown,
	-- Design §9.4) — surfaced on the Connected page in place of the address
	self.core:onTransportStatus(function(status)
		if not self:isConnected() then
			return
		end

		if status.kind == "reconnecting" then
			self.transportStatus:set(`Reconnecting in {status.secondsLeft}s (attempt {status.attempt})…`)
			self:setIcon("Warn")
		elseif status.kind == "connecting" then
			self.transportStatus:set("Reconnecting…")
		elseif status.kind == "disconnected" then
			self.transportStatus:set("Connection lost")
			self:setIcon("Warn")
		elseif status.kind == "connected" then
			self.transportStatus:set(nil)
			self:setIcon("Ok")
		end
	end)

	self.core:onSync(function(kind, data)
		self.lastSync:set(os.time())
		self.lastSyncKind:set(kind == "SyncChanges" and "Server" or kind == "SyncbackChanges" and "Client" or "None")

		if kind == "SyncDetails" then
			project:set(data)
		end
	end)

	self.core:run():catch(function(err)
		loading = false

		if generation ~= self.connectGeneration then
			return
		end

		if Core.wasExitGraceful(err) or canceled then
			self:disconnect()
			self:home()
			return
		end

		self:setPage(Error {
			App = self,
			Message = err.message or tostring(err),
		})

		self:setIcon("Error")

		self:disconnect()

		-- A non-retryable server shutdown halts the retry loop by design
		-- (Design §9.4)
		if Config:get("AutoReconnect") and not Core.wasFatal(err) then
			task.wait(RECONNECT_INTERVAL)

			if self.currentPage.Name == "ConnectionError" and self.lastUpdate + RECONNECT_INTERVAL <= os.clock() then
				self:connect(true)
			end
		end
	end)
end

function App:disconnect(cancel: boolean?)
	self.lastUpdate = os.clock()
	self.connectGeneration += 1
	self.transportStatus:set(nil)
	self.diskReview:set(nil)

	-- Drop whatever the connection flow was doing (stale scans and waits
	-- abort through the generation bump)
	self:dispatch({ kind = "reset" })

	if self.core then
		if cancel then
			self.onCanceled:Fire()
		end

		self.core:stop()
		self.core = nil
	end
end

function App:isConnected()
	return self.core and self.core.status == Core.Status.Connected
end

return App
