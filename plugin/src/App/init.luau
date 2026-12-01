local RunService = game:GetService("RunService")
local TweenService = game:GetService("TweenService")

local plugin = script:FindFirstAncestorWhichIsA("Plugin")

local Polaris = script:FindFirstAncestor("Polaris")
local Packages = Polaris.Packages
local Helpers = Polaris.Helpers

local Components = script.Components
local Widgets = script.Widgets
local Pages = script.Pages

local Fusion = require(Packages.Fusion)
local Signal = require(Packages.Signal)

local manifest = require(Polaris.manifest)
local Config = require(Polaris.Config)
local Log = require(Polaris.Log)
local Types = require(Polaris.Types)
local Util = require(Polaris.Util)
local Core = require(Polaris.Core)
local describeChanges = require(Helpers.describeChanges)

local Assets = require(script.Assets)
local Loader = require(script.Loader)
local Theme = require(script.Theme)

local Toolbar = require(Components.Plugin.Toolbar)
local ToolbarButton = require(Components.Plugin.ToolbarButton)
local Widget = require(Components.Plugin.Widget)
local ScrollingContainer = require(Components.ScrollingContainer)
local Container = require(Components.Container)
local Padding = require(Components.Padding)
local Image = require(Components.Image)
local Text = require(Components.Text)
local List = require(Components.List)

local NotConnected = require(Pages.NotConnected)
local Connecting = require(Pages.Connecting)
local Connected = require(Pages.Connected)
local Unavailable = require(Pages.Unavailable)
local Prompt = require(Pages.Prompt)
local Error = require(Pages.Error)

local Settings = require(Widgets.Settings)
local Help = require(Widgets.Help)
local Diff = require(Widgets.Diff)

local New = Fusion.New
local Value = Fusion.Value
local Spring = Fusion.Spring
local OnEvent = Fusion.OnEvent
local OnChange = Fusion.OnChange
local Observer = Fusion.Observer
local Computed = Fusion.Computed
local Children = Fusion.Children
local cleanup = Fusion.cleanup
local peek = Fusion.peek

local RECONNECT_INITIAL = 1
local RECONNECT_MAX = 5
local AUTO_CONNECT_INTERVAL = 2
local PORT_SCAN_START = 8000
local PORT_SCAN_END = 8010
local MAX_SYNC_LOG = 8

local ClientError = require(Polaris.Client.Error)

local function isTransientConnectionError(err: any): boolean
	if type(err) ~= "table" then
		return false
	end
	return err == ClientError.ConnectFail
		or err == ClientError.ConnectionClosed
		or err == ClientError.Timedout
		or err == ClientError.DnsResolve
end

local App = {}
App.__index = App

function App.new()
	Loader.load()

	local self = setmetatable({}, App)

	self.core = nil
	self.lastUpdate = os.clock()
	self.reconnectDelay = RECONNECT_INITIAL
	self.onCanceled = Signal.new()
	self.userDisconnected = false

	self.host = Config:get("Host")
	self.port = Config:get("Port")

	self.lastSync = Value(os.time())
	self.lastSyncKind = Value("Unknown")

	-- Real sync state, driven by Core instead of assumed by the interface
	self.syncState = Value("Synced")
	self.syncError = Value("")
	self.statusMessage = Value(`Waiting for polaris serve on {self.host}:{self.port}...`)
	self.discoveredServers = Value({})
	self.selectedPort = Value(self.port)
	self.isScanning = Value(false)
	self.syncLog = Value({})
	self.autoConnect = Value(Config:get("AutoConnect"))

	Config:onChanged("AutoConnect", function(val)
		self.autoConnect:set(val == true)
		if val == true then
			self.userDisconnected = false
		end
	end)

	self.rootSize = Value(Vector2.new(280, 340))
	self.icon = Value(Assets.Polaris.Logo)
	self.pages = Value({})

	self.settingsWidget = Value(nil)
	self.helpWidget = Value(nil)
	self.diffWidget = Value(nil)

	local isOpen = Value(false)

	local toolbarButton = ToolbarButton {
		Toolbar = Toolbar {
			Name = "Dervex Tools",
		},
		Name = "Polaris",
		ToolTip = "Open Polaris Dock Panel",
		Image = self.icon,
		[OnEvent "Click"] = function()
			isOpen:set(not peek(isOpen))
		end,
	}

	Widget {
		Name = "Polaris",
		InitialDockTo = Enum.InitialDockState.Right,
		FloatingSize = Vector2.new(300, 380),
		MinimumSize = Vector2.new(250, 220),
		Enabled = isOpen,
		[OnChange "Enabled"] = function(isEnabled)
			isOpen:set(isEnabled)
		end,
		[OnChange "AbsoluteSize"] = function(size)
			self.rootSize:set(size)
		end,
		[Children] = self.pages,
	}

	plugin.Unloading:Connect(Observer(isOpen):onChange(function()
		toolbarButton:SetActive(peek(isOpen))
	end))

	toolbarButton:SetActive(peek(isOpen))

	if RunService:IsEdit() then
		self:home()
		self:startBoundProbe()
	else
		self:setPage(Unavailable())
	end

	return self
end

function App:appendSyncLog(dir: string, items: { string })
	local current = peek(self.syncLog)
	local nextList = {}
	local stamp = os.date("%H:%M:%S")

	for i = #items, 1, -1 do
		table.insert(nextList, {
			time = stamp,
			dir = dir,
			text = items[i],
		})
	end

	for _, existing in current do
		if #nextList >= MAX_SYNC_LOG then
			break
		end
		table.insert(nextList, existing)
	end

	self.syncLog:set(nextList)
end

function App:setAutoConnect(enabled: boolean)
	Config:set("AutoConnect", enabled, "Global")
	self.autoConnect:set(enabled)
	if enabled then
		self.userDisconnected = false
	end
end

-- Scans ports 8000..8010 (plus configured port if outside that range) in parallel
-- so the user sees all active Polaris projects (e.g. SharkMarket :8003, Overgrown :8002)
-- instead of hanging blindly on localhost:8000.
function App:scanPorts(manual: boolean?): { Types.DiscoveredServer }
	if peek(self.isScanning) and not manual then
		return peek(self.discoveredServers)
	end

	self.isScanning:set(true)

	local Client = require(Polaris.Client)
	local https = Config:get("Https")
	local host = self.host
	local ports = {}
	local seenPort = {}

	for p = PORT_SCAN_START, PORT_SCAN_END do
		table.insert(ports, p)
		seenPort[p] = true
	end
	if type(self.port) == "number" and not seenPort[self.port] then
		table.insert(ports, self.port)
	end

	local results: { Types.DiscoveredServer } = {}
	local remaining = #ports
	local doneSignal = Signal.new()

	for _, port in ports do
		task.spawn(function()
			local probe = Client.new(host, port, https)
			local ok, details = pcall(function()
				return probe:fetchDetails(1.0):expect()
			end)

			if ok and details and type(details.name) == "string" then
				local placeMatch = details.placeIds ~= nil
					and game.PlaceId ~= 0
					and table.find(details.placeIds, game.PlaceId) ~= nil
				local gameMatch = details.gameId ~= nil
					and game.GameId ~= 0
					and details.gameId == game.GameId

				table.insert(results, {
					port = port,
					name = details.name,
					placeIds = details.placeIds or {},
					gameId = details.gameId,
					scriptsOnly = details.scriptsOnly == true,
					isBoundMatch = placeMatch or gameMatch,
					label = `{details.name} :{port}`,
				})
			end

			remaining -= 1
			if remaining <= 0 then
				doneSignal:Fire()
			end
		end)
	end

	if remaining > 0 then
		doneSignal:Wait()
	end

	table.sort(results, function(a, b)
		if a.isBoundMatch ~= b.isBoundMatch then
			return a.isBoundMatch
		end
		return a.port < b.port
	end)

	self.discoveredServers:set(results)

	-- Keep selectedPort pointing to a valid discovered server when available
	local currentSel = peek(self.selectedPort)
	local selFound = false
	for _, srv in results do
		if srv.port == currentSel then
			selFound = true
			break
		end
	end
	if not selFound and #results > 0 then
		self.selectedPort:set(results[1].port)
	end

	self.isScanning:set(false)
	return results
end

function App:switchServer(port: number)
	self.userDisconnected = false
	self:disconnect(true)
	self.port = port
	self.selectedPort:set(port)
	Config:set("Port", port, "Place")
	self:appendSyncLog("->", { `Switch to :{port}` })
	self:connect(false)
end

function App:forcePush()
	if not self.core or self.core.status ~= Core.Status.Connected then
		return
	end

	self.syncState:set("Syncing")
	self.syncError:set("")

	self.core.client
		:forcePush(true)
		:andThen(function(res)
			if type(res) == "table" and res.ok then
				self.syncState:set("Synced")
				self.syncError:set("")
				self.lastSync:set(os.time())
				self.lastSyncKind:set("Server")
				local checked = res.checkedScripts or 0
				local updates = res.updates or 0
				local label = if res.inSync
					then `Force Push OK ({checked} scripts in sync)`
					else `Force Push ({updates} updated, mismatch)`
				self:appendSyncLog("✓", { label })
			else
				local errMsg = (type(res) == "table" and res.error) or "Force Push failed"
				if type(res) == "table" and type(res.compileErrors) == "table" and #res.compileErrors > 0 then
					local first = res.compileErrors[1]
					errMsg = `{first.file}:{first.line}: {first.msg}`
				end
				self.syncState:set("Error")
				self.syncError:set(tostring(errMsg))
				self:appendSyncLog("!", { tostring(errMsg) })
			end
		end)
		:catch(function(err)
			local msg = if type(err) == "table" and err.message then err.message else tostring(err)
			self.syncState:set("Error")
			self.syncError:set(msg)
			self:appendSyncLog("!", { `Force Push: {msg}` })
		end)
end

-- Silently polls/scans ports 8000..8010 every 2s when disconnected and
-- auto-connects without freezing or popping up modals when:
-- 1. A discovered server matches this PlaceId/GameId (auto-switches port!), OR
-- 2. AutoConnect is enabled and configured port or single active server is up.
function App:startBoundProbe()
	task.spawn(function()
		local connectedTicks = 0

		while true do
			if not self.core then
				connectedTicks = 0
				local servers = self:scanPorts(false)
				local target = `{self.host}:{self.port}`

				if #servers == 0 then
					self.statusMessage:set(`Waiting for polaris serve on {target}...`)
				elseif not self.core then
					-- Prefer a server explicitly bound to this PlaceId/GameId
					local boundMatch: Types.DiscoveredServer? = nil
					local portMatch: Types.DiscoveredServer? = nil
					for _, srv in servers do
						if srv.isBoundMatch and not boundMatch then
							boundMatch = srv
						end
						if srv.port == self.port then
							portMatch = srv
						end
					end

					local autoEnabled = Config:get("AutoConnect") and not self.userDisconnected
					local boundAutoEnabled = Config:get("AutoConnectBound") and not self.userDisconnected
					local chosen: Types.DiscoveredServer? = nil

					if boundMatch and (boundAutoEnabled or autoEnabled) then
						chosen = boundMatch
					elseif portMatch and autoEnabled then
						chosen = portMatch
					elseif #servers == 1 and autoEnabled then
						chosen = servers[1]
					end

					if chosen then
						if chosen.port ~= self.port then
							self.port = chosen.port
							self.selectedPort:set(chosen.port)
							Config:set("Port", chosen.port, "Place")
						end
						Log.info("Auto-connecting to Polaris project:", chosen.label)
						self.statusMessage:set(`Connecting to {chosen.label}...`)
						self:connect(true)
					else
						local labels = {}
						for _, srv in servers do
							table.insert(labels, srv.label)
						end
						if portMatch then
							self.statusMessage:set(`Server ready: {portMatch.label} — click Connect`)
						else
							self.statusMessage:set(
								`No server on :{self.port}. Active: {table.concat(labels, ", ")}`
							)
						end
					end
				end
			else
				connectedTicks += 1
				if connectedTicks >= 4 then
					connectedTicks = 0
					self:scanPorts(false)
				end
			end

			task.wait(AUTO_CONNECT_INTERVAL)
		end
	end)
end

function App:setIcon(icon: ("Ok" | "Warn" | "Error")?)
	if icon == "Ok" then
		self.icon:set(Assets.Polaris.LogoOk)
	elseif icon == "Warn" then
		self.icon:set(Assets.Polaris.LogoWarn)
	elseif icon == "Error" then
		self.icon:set(Assets.Polaris.LogoError)
	else
		self.icon:set(Assets.Polaris.Logo)
	end
end

function App:setPage(page)
	local pages = peek(self.pages)

	for id, child in pages do
		if child._finished then
			page[id] = nil
			continue
		end

		task.spawn(function()
			child._destructor(child._value)
			child._finished = true
		end)
	end

	local size = Value(UDim2.fromScale(1, 1))

	-- Extremely hacky way to smoothly transition between pages
	page = Computed(function()
		return New "Frame" {
			AnchorPoint = Vector2.new(0.5, 0.5),
			Position = UDim2.fromScale(0.5, 0.5),
			Size = Spring(size, 10),
			BackgroundColor3 = Theme.Colors.Background,
			BorderSizePixel = 0,
			[Children] = {
				-- Polaris backdrop: a very subtle brand gradient instead of a flat fill
				New "UIGradient" {
					Rotation = 55,
					Color = Computed(function(use)
						if use(Theme.IsDark) then
							return ColorSequence.new({
								ColorSequenceKeypoint.new(0, Color3.fromRGB(12, 17, 33)),
								ColorSequenceKeypoint.new(1, Color3.fromRGB(23, 15, 41)),
							})
						end

						return ColorSequence.new(Color3.fromRGB(246, 249, 255))
					end),
				},
				ScrollingContainer {
					Size = UDim2.fromScale(1, 1),
					ScrollBar = true,
					[Children] = {
						List {
							VerticalAlignment = Enum.VerticalAlignment.Top,
							HorizontalAlignment = Enum.HorizontalAlignment.Center,
							Spacing = 8,
						},
						Padding {
							Padding = 10,
						},
						Container {
							Size = UDim2.new(1, 0, 0, 24),
							AutomaticSize = Enum.AutomaticSize.None,
							[Children] = {
								Image {
									Size = UDim2.fromOffset(105, 24),
									Image = Assets.Polaris.Banner,
								},
								Text {
									AnchorPoint = Vector2.new(1, 0.5),
									Position = UDim2.new(1, -2, 0.5, 0),
									Text = `v{manifest.package.version}`,
									Color = Theme.Colors.TextDimmed,
									TextSize = Theme.TextSize.Small,
								},
							},
						},
						Container {
							Size = UDim2.fromScale(1, 0),
							[Children] = page,
						},
					},
				},
			},
		}
	end, function(page)
		if not page then
			return
		end

		local TWEEN_INFO = TweenInfo.new(0.2, Enum.EasingStyle.Sine, Enum.EasingDirection.Out)
		TweenService:Create(page, TWEEN_INFO, { BackgroundTransparency = 1 }):Play()

		for _, descendant in page:GetDescendants() do
			local properties = {}

			if descendant:IsA("GuiObject") then
				if descendant:IsA("GuiButton") then
					descendant.Active = false
				end

				properties.BackgroundTransparency = 1

				if descendant:IsA("TextLabel") or descendant:IsA("TextButton") or descendant:IsA("TextBox") then
					properties.TextTransparency = 1
				elseif descendant:IsA("ImageLabel") or descendant:IsA("ImageButton") then
					properties.ImageTransparency = 1
				end
			end

			if descendant:IsA("UIStroke") then
				properties.Transparency = 1
			end

			if next(properties) then
				TweenService:Create(descendant, TWEEN_INFO, properties):Play()
			end
		end

		page.ZIndex = 2

		size:set(UDim2.fromScale(1.2, 1))

		task.wait(0.2)
		cleanup(page)
	end)

	pages[Util.generateGUID()] = page
	self.pages:set(pages)
end

function App:home()
	self.lastUpdate = os.clock()

	self:setPage(NotConnected {
		App = self,
		Host = self.host,
		Port = self.port,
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

-- A confirmation can also be answered from outside Studio with
-- `polaris consent`, which is what lets an agent unblock a session without a
-- click. The interface stays the primary way to answer
function App:awaitConsent(kind: string, message: string, signal: any, acceptValue: string): string
	local finished = false

	if self.core then
		self.core:announceConsent(kind, message)

		task.spawn(function()
			while not finished and self.core do
				task.wait(1)

				local ok, decision = pcall(function()
					return self.core and self.core:consentDecision():expect()
				end)

				if ok and decision and not finished then
					signal:Fire(if decision == "accept" then acceptValue else "Cancel")

					return
				end
			end
		end)
	end

	local choice = signal:Wait()
	finished = true

	-- Whatever answered it, the server should stop reporting the prompt
	if self.core then
		self.core:clearConsent()
	end

	return choice
end

function App:connect(silent: boolean?)
	self.userDisconnected = false
	local project = Value({})
	local canceled = false
	local loading = true

	self.core = Core.new(self.host, self.port)

	self.syncState:set("Syncing")
	self.syncError:set("")

	if not silent then
		task.spawn(function()
			task.wait(0.2)

			if not self:isConnected() and loading then
				self:setPage(Connecting {
					App = self,
				})
			end
		end)
	end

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

			local choice = self:awaitConsent("changes", message, signal, "Accept")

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

			result = self:awaitConsent("project", message, signal, "Continue") == "Continue"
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
		self.reconnectDelay = RECONNECT_INITIAL
		project:set(projectDetails)

		self.syncState:set("Synced")
		self.syncError:set("")

		self.lastSync:set(os.time())

		self.lastSyncKind:set(Config:get("InitialSyncPriority"))

		self:setPage(Connected {
			App = self,
			Project = project,
		})

		self:appendSyncLog("✓", { `Connected: {projectDetails.name} :{self.port}` })
		self:setIcon("Ok")
	end)

	self.core:onSyncLog(function(dir, items)
		self:appendSyncLog(dir, items)
	end)

	self.core:onSync(function(kind, data)
		self.lastSync:set(os.time())
		self.lastSyncKind:set(
			(kind == "SyncChanges" or kind == "SyncDetails") and "Server"
				or kind == "SyncbackChanges" and "Client"
				or "None"
		)

		if kind == "SyncDetails" then
			project:set(data)
		end
	end)

	self.core:onProgress(function(state, detail)
		self.syncState:set(state)

		if state == "Error" then
			self.syncError:set(
				if type(detail) == "string"
					then detail
					elseif detail and detail.message then detail.message
					else tostring(detail)
			)

			self:setIcon("Error")
		elseif state == "Syncing" then
			self:setIcon("Warn")
		else
			self.syncError:set("")

			self:setIcon("Ok")
		end
	end)

	self.core:run():catch(function(err)
		loading = false

		if Core.wasExitGraceful(err) or canceled then
			self:disconnect()
			self:home()
			return
		end

		local target = `{self.host}:{self.port}`

		-- Never block the Studio viewport with a full-screen Error popup when a server
		-- disconnects or restarts: stay inside the compact dock widget while the 2s
		-- auto-connect loop silently reconnects or lists other active ports.
		if isTransientConnectionError(err) or Config:get("AutoReconnect") then
			local errText = if type(err) == "table" and err.message then err.message else tostring(err)
			self.syncState:set("Error")
			self.syncError:set(`Disconnected from {target}: {errText}`)
			self.statusMessage:set(`Reconnecting to {target}...`)
			self:appendSyncLog("!", { `Disconnected :{self.port}` })
			self:disconnect()
			self:home()
			self:setIcon("Warn")
			return
		end

		self:setPage(Error {
			App = self,
			Message = err.message or tostring(err),
		})

		self.syncState:set("Error")
		self.syncError:set(err.message or tostring(err))

		self:setIcon("Error")

		self:disconnect()
	end)
end

function App:disconnect(cancel: boolean?, manual: boolean?)
	self.lastUpdate = os.clock()
	if manual then
		self.userDisconnected = true
	end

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

function App:setHost(host: string)
	self.host = host
	if not self.core then
		self.statusMessage:set(`Waiting for polaris serve on {self.host}:{self.port}...`)
	end
end

function App:setPort(port: number)
	self.port = port
	if not self.core then
		self.statusMessage:set(`Waiting for polaris serve on {self.host}:{self.port}...`)
	end
end

return App
