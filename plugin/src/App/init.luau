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
local Place = require(Polaris.Place)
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
local FULL_SCAN_EVERY_TICKS = 4
local PROBE_TIMEOUT_SECONDS = 3.0
local PROBE_MAX_CONCURRENCY = 3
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

local function isLoopbackHost(host: string): boolean
	return host == "localhost" or host == "127.0.0.1" or host == "::1"
end

local function sameTargetHost(a: string, b: string): boolean
	if a == b then
		return true
	end
	return isLoopbackHost(a) and isLoopbackHost(b)
end

local function normalizePlaceName(name: string?): string
	if type(name) ~= "string" then
		return ""
	end
	local s = name:match("^%s*(.-)%s*$") or ""
	s = s:gsub("%.rbxlx$", ""):gsub("%.rbxl$", "")
	return (s:match("^%s*(.-)%s*$") or ""):lower()
end

local function matchesRemoteTarget(target: Types.PluginTarget, currentPort: number, isConnected: boolean): boolean
	local hasScope = false

	if target.placeIds and #target.placeIds > 0 then
		hasScope = true
		if game.PlaceId == 0 or not table.find(target.placeIds, game.PlaceId) then
			return false
		end
	end

	if target.gameId and target.gameId ~= 0 then
		hasScope = true
		if game.GameId == 0 or target.gameId ~= game.GameId then
			return false
		end
	end

	if type(target.placeName) == "string" and target.placeName ~= "" then
		hasScope = true
		local expected = normalizePlaceName(target.placeName)
		local actual = normalizePlaceName(Place.Name)
		if
			expected ~= ""
			and (
				actual == ""
				or (
					actual ~= expected
					and not string.find(actual, expected, 1, true)
					and not string.find(expected, actual, 1, true)
				)
			)
		then
			return false
		end
	end

	if type(target.fromPort) == "number" then
		hasScope = true
		if target.fromPort ~= currentPort then
			return false
		end
	end

	-- Never hijack an already-connected Studio window on an unscoped, non-forced broadcast
	if isConnected and not hasScope and target.force ~= true then
		return false
	end

	return true
end

local function persistSetting(setting: Config.Setting, value: any)
	-- Config:set now preserves Place-level overrides cleanly without touching Global
	Config:set(setting, value, "Place")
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
	self.lastAppliedTargetNonce = 0
	self.lastSeenTargetNonce = 0
	self.pendingRemoteTarget = nil :: Types.PluginTarget?
	self.portCooldownUntil = {} :: { [number]: number }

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
		print(
			`[Polaris] Ready v{manifest.package.version} (target={self.host}:{self.port}, autoConnect={Config:get("AutoConnect")})`
		)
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

-- Probes a specific list of ports with bounded concurrency so Windows WinInet
-- never piles up stale closed-port connections (which previously starved live
-- ports like :8004 and the :8000 redirect beacon past a 1s timeout).
function App:probePorts(ports: { number }, manual: boolean?): { Types.DiscoveredServer }
	local Client = require(Polaris.Client)
	local https = Config:get("Https")
	-- Always use "localhost" for loopback: Roblox Studio 0.751+ blocks raw loopback IPs
	-- (127.0.0.1 / ::1) with "Request to private/reserved IP addresses is not allowed".
	local probeHost = if self.host == "127.0.0.1" or self.host == "::1" or self.host == "[::1]"
		then "localhost"
		else self.host

	local now = os.clock()
	local filtered = {}
	for _, port in ports do
		local cooldown = self.portCooldownUntil[port]
		if manual or not cooldown or now >= cooldown then
			table.insert(filtered, port)
		end
	end

	if #filtered == 0 then
		return {}
	end

	local results: { Types.DiscoveredServer } = {}
	local newestTarget: Types.PluginTarget? = nil
	local nextIndex = 1
	local active = 0
	local total = #filtered
	local completed = 0
	local doneSignal = Signal.new()

	local function launchNext()
		while active < PROBE_MAX_CONCURRENCY and nextIndex <= total do
			local port = filtered[nextIndex]
			nextIndex += 1
			active += 1

			task.spawn(function()
				local probe = Client.new(probeHost, port, https)
				local ok, details = pcall(function()
					return probe:fetchDetails(PROBE_TIMEOUT_SECONDS):expect()
				end)

				if ok and details then
					self.portCooldownUntil[port] = nil
					self.loggedProbeErrors = nil
					local target = details.pluginTarget
					if
						type(target) == "table"
						and type(target.port) == "number"
						and type(target.nonce) == "number"
						and matchesRemoteTarget(target, self.port, self.core ~= nil)
					then
						if not newestTarget or target.nonce > newestTarget.nonce then
							newestTarget = target
						end
					end

					if not details.redirectOnly and type(details.name) == "string" and details.name ~= "" then
						local hasPlaceBinding = details.placeIds ~= nil and #details.placeIds > 0
						local hasGameBinding = details.gameId ~= nil and details.gameId ~= 0
						local placeMatch = hasPlaceBinding
							and game.PlaceId ~= 0
							and table.find(details.placeIds, game.PlaceId) ~= nil
						local gameMatch = hasGameBinding
							and game.GameId ~= 0
							and details.gameId == game.GameId
						local isBoundMismatch = (hasPlaceBinding and not placeMatch)
							or (hasGameBinding and not gameMatch)

						local localName = normalizePlaceName(Place.Name)
						local projName = normalizePlaceName(details.name)
						local isNameMatch = localName ~= ""
							and projName ~= ""
							and localName ~= "place1"
							and localName ~= "baseplate"
							and (localName == projName)

						local isOccupiedByOther = details.occupied == true
							and not (self.core ~= nil and self.port == port)

						table.insert(results, {
							port = port,
							name = details.name,
							placeIds = details.placeIds or {},
							gameId = details.gameId,
							scriptsOnly = details.scriptsOnly == true,
							occupied = isOccupiedByOther,
							connectedClient = details.connectedClient,
							isBoundMatch = placeMatch or gameMatch,
							isBoundMismatch = isBoundMismatch,
							isNameMatch = isNameMatch,
							label = `{details.name} :{port}`,
						})
					end
				elseif details == ClientError.Timedout then
					-- Avoid stacking another WinInet request onto a port that is still timing out
					self.portCooldownUntil[port] = os.clock() + 5.0
				elseif
					details ~= nil
					and details ~= ClientError.ConnectFail
					and details ~= ClientError.ConnectionClosed
				then
					-- Surface non-timeout, non-connection-refused probe errors (e.g. HttpRequestsDenied,
					-- DNS/TLS failures) once per distinct message so Studio Output never fails silently.
					local errMsg = if type(details) == "table" and type(details.message) == "string"
						then details.message
						else tostring(details)
					self.loggedProbeErrors = self.loggedProbeErrors or {}
					if not self.loggedProbeErrors[errMsg] then
						self.loggedProbeErrors[errMsg] = true
						warn("[Polaris] probe error:", errMsg)
					end
				end

				active -= 1
				completed += 1
				if completed >= total then
					doneSignal:Fire()
				else
					launchNext()
				end
			end)
		end
	end

	launchNext()
	if completed < total then
		doneSignal:Wait()
	end

	if newestTarget then
		self.lastSeenTargetNonce = math.max(self.lastSeenTargetNonce, newestTarget.nonce)
		self.pendingRemoteTarget = newestTarget
	end

	table.sort(results, function(a, b)
		if a.isBoundMatch ~= b.isBoundMatch then
			return a.isBoundMatch
		end
		if (a.occupied == true) ~= (b.occupied == true) then
			return a.occupied ~= true
		end
		if (a.isNameMatch == true) ~= (b.isNameMatch == true) then
			return a.isNameMatch == true
		end
		return a.port < b.port
	end)

	return results
end

-- Fast-path probe of only the configured port and control rendezvous port 8000
-- (1-2 requests total) so live servers and remote port-switch beacons respond
-- in milliseconds without ever being queued behind closed ports.
function App:fastProbe(): { Types.DiscoveredServer }
	local ports = {}
	if type(self.port) == "number" then
		table.insert(ports, self.port)
	end
	if self.port ~= PORT_SCAN_START then
		table.insert(ports, PORT_SCAN_START)
	end

	local results = self:probePorts(ports, true)
	if #results > 0 then
		self.discoveredServers:set(results)
		local currentSel = peek(self.selectedPort)
		local selFound = false
		for _, srv in results do
			if srv.port == currentSel then
				selFound = true
				break
			end
		end
		if not selFound then
			self.selectedPort:set(results[1].port)
		end
	end

	return results
end

-- Scans ports 8000..8010 (plus configured port if outside that range) with
-- bounded concurrency so the user sees all active Polaris projects without
-- saturating Studio's WinInet connection pool.
function App:scanPorts(manual: boolean?): { Types.DiscoveredServer }
	if peek(self.isScanning) and not manual then
		return peek(self.discoveredServers)
	end

	self.isScanning:set(true)

	local ports = {}
	local seenPort = {}

	-- Prioritize configured port and port 8000 first
	if type(self.port) == "number" then
		table.insert(ports, self.port)
		seenPort[self.port] = true
	end
	for p = PORT_SCAN_START, PORT_SCAN_END do
		if not seenPort[p] then
			table.insert(ports, p)
			seenPort[p] = true
		end
	end

	local results = self:probePorts(ports, manual)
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

function App:applyRemoteTarget(target: Types.PluginTarget): boolean
	if type(target) ~= "table" or type(target.port) ~= "number" or target.port < 1 or target.port > 65535 then
		return false
	end

	local nonce = if type(target.nonce) == "number" then target.nonce else 0
	if nonce <= self.lastAppliedTargetNonce then
		return false
	end

	if not matchesRemoteTarget(target, self.port, self.core ~= nil) then
		return false
	end

	self.lastAppliedTargetNonce = nonce
	self.lastSeenTargetNonce = math.max(self.lastSeenTargetNonce, nonce)

	local targetHost = if type(target.host) == "string" and target.host ~= "" then target.host else self.host
	if self.core and sameTargetHost(self.host, targetHost) and self.port == target.port then
		return false
	end

	self:switchServer(target.port, targetHost, true)
	return true
end

function App:switchServer(port: number, host: string?, remote: boolean?)
	if not remote then
		self.lastAppliedTargetNonce = math.max(self.lastAppliedTargetNonce, self.lastSeenTargetNonce)
	end

	self.userDisconnected = false
	self:disconnect(true)

	if type(host) == "string" and host ~= "" then
		self.host = host
		persistSetting("Host", host)
	end

	self.port = port
	self.selectedPort:set(port)
	persistSetting("Port", port)
	self.statusMessage:set(`Switching to {self.host}:{port}...`)
	self:appendSyncLog("->", { if remote then `Remote switch :{port}` else `Switch to :{port}` })
	if remote then
		print(`[Polaris] Remote switch -> {self.host}:{port}`)
	end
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
		-- Run a full 8000..8010 discovery once on startup if fast-path finds nothing,
		-- then throttle full scans to every FULL_SCAN_EVERY_TICKS ticks.
		local disconnectedTicks = FULL_SCAN_EVERY_TICKS - 1

		while true do
			if not self.core then
				connectedTicks = 0
				-- Always check configured port + port 8000 first (fast path, 1-2 requests)
				-- so live servers and remote switch beacons respond immediately.
				local servers = self:fastProbe()

				if self.pendingRemoteTarget and self:applyRemoteTarget(self.pendingRemoteTarget) then
					disconnectedTicks = 0
				else
					local hasFreeCandidate = false
					for _, srv in servers do
						if not srv.occupied and not srv.isBoundMismatch then
							hasFreeCandidate = true
							break
						end
					end

					-- Run the wider 8000..8010 scan when fast-path found no free matching
					-- server (e.g. :8000 is occupied by another Studio window), throttled
					-- so WinInet never gets saturated.
					if not hasFreeCandidate then
						disconnectedTicks += 1
						if disconnectedTicks >= FULL_SCAN_EVERY_TICKS then
							disconnectedTicks = 0
							servers = self:scanPorts(false)
						end
					else
						disconnectedTicks = 0
					end

					local target = `{self.host}:{self.port}`

					if self.pendingRemoteTarget and self:applyRemoteTarget(self.pendingRemoteTarget) then
						-- Remote switch directive applied immediately
					elseif #servers == 0 then
						self.statusMessage:set(`Waiting for polaris serve on {target}...`)
					elseif not self.core then
						-- Never auto-connect to a server already occupied by another Studio
						-- window or bound to a different PlaceId/GameId.
						local freeServers: { Types.DiscoveredServer } = {}
						local boundMatch: Types.DiscoveredServer? = nil
						local nameMatch: Types.DiscoveredServer? = nil
						local portMatch: Types.DiscoveredServer? = nil
						for _, srv in servers do
							if srv.occupied or srv.isBoundMismatch then
								continue
							end
							table.insert(freeServers, srv)
							if srv.isBoundMatch and not boundMatch then
								boundMatch = srv
							end
							if srv.isNameMatch and not nameMatch then
								nameMatch = srv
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
						elseif nameMatch and autoEnabled then
							chosen = nameMatch
						elseif portMatch and autoEnabled then
							chosen = portMatch
						elseif #freeServers == 1 and autoEnabled then
							chosen = freeServers[1]
						end

						if chosen then
							if chosen.port ~= self.port then
								self.port = chosen.port
								self.selectedPort:set(chosen.port)
								persistSetting("Port", chosen.port)
							end
							Log.info("Auto-connecting to Polaris project:", chosen.label)
							self.statusMessage:set(`Connecting to {chosen.label}...`)
							self:connect(true)
						elseif #freeServers == 0 then
							self.statusMessage:set(`Active servers are in use by other Studio windows or places`)
						else
							local labels = {}
							for _, srv in freeServers do
								table.insert(labels, srv.label)
							end
							if portMatch then
								self.statusMessage:set(`Server ready: {portMatch.label} — click Connect`)
							else
								self.statusMessage:set(
									`No server on :{self.port}. Free: {table.concat(labels, ", ")}`
								)
							end
						end
					end
				end
			else
				disconnectedTicks = 0
				connectedTicks += 1
				if connectedTicks >= 4 then
					connectedTicks = 0
					self:fastProbe()
					if self.pendingRemoteTarget then
						self:applyRemoteTarget(self.pendingRemoteTarget)
					end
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
	local wasConnected = false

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
		wasConnected = true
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
		print(`[Polaris] Connected: {projectDetails.name} ({self.host}:{self.port})`)
		self:setIcon("Ok")
	end)

	self.core:onSyncLog(function(dir, items)
		self:appendSyncLog(dir, items)
	end)

	self.core:onSwitchServer(function(data)
		local port = data.port
		if type(port) ~= "number" or port < 1 or port > 65535 then
			return
		end
		if type(data.nonce) == "number" and data.nonce > 0 then
			if data.nonce <= self.lastAppliedTargetNonce then
				return
			end
			self.lastAppliedTargetNonce = data.nonce
			self.lastSeenTargetNonce = math.max(self.lastSeenTargetNonce, data.nonce)
		end

		local targetHost = if type(data.host) == "string" and data.host ~= "" then data.host else self.host
		if sameTargetHost(self.host, targetHost) and self.port == port then
			return
		end

		task.defer(function()
			self:switchServer(port, targetHost, true)
		end)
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
		local wantsSilentReconnect = self.core ~= nil and self.core.silentReconnect == true

		if (Core.wasExitGraceful(err) and not wantsSilentReconnect) or canceled then
			self:disconnect()
			self:home()
			return
		end

		local target = `{self.host}:{self.port}`

		-- Never block the Studio viewport with a full-screen Error popup or spam Output
		-- in a tight retry loop when a server disconnects/restarts: return cleanly to the
		-- NotConnected view and let startBoundProbe() (2s probed auto-connect) reconnect
		-- silently once a healthy server actually responds.
		if wantsSilentReconnect or isTransientConnectionError(err) or Config:get("AutoReconnect") then
			local errText = if type(err) == "table" and err.message then err.message else tostring(err)
			if wasConnected or not silent then
				Log.warn(`Disconnected from {target} ({errText}); waiting silently for server...`)
				self:appendSyncLog("->", { `Waiting :{self.port}` })
			end
			self.portCooldownUntil[self.port] = nil
			self.syncState:set("Disconnected")
			self.syncError:set("")
			self.statusMessage:set(`Waiting for polaris serve on {target}...`)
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
	self.lastAppliedTargetNonce = math.max(self.lastAppliedTargetNonce, self.lastSeenTargetNonce)
	self.host = host
	if not self.core then
		self.statusMessage:set(`Waiting for polaris serve on {self.host}:{self.port}...`)
	end
end

function App:setPort(port: number)
	self.lastAppliedTargetNonce = math.max(self.lastAppliedTargetNonce, self.lastSeenTargetNonce)
	self.port = port
	if not self.core then
		self.statusMessage:set(`Waiting for polaris serve on {self.host}:{self.port}...`)
	end
end

return App
