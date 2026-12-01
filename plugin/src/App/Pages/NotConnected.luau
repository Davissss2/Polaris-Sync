local Polaris = script:FindFirstAncestor("Polaris")
local App = Polaris.App
local Components = App.Components
local Util = Components.Util

local Fusion = require(Polaris.Packages.Fusion)

local Config = require(Polaris.Config)
local Theme = require(App.Theme)
local filterHost = require(Util.filterHost)
local filterPort = require(Util.filterPort)

local TextButton = require(Components.TextButton)
local IconButton = require(Components.IconButton)
local Checkbox = require(Components.Checkbox)
local ServerSelector = require(Components.ServerSelector)
local SyncLogPanel = require(Components.SyncLogPanel)
local Container = require(Components.Container)
local Padding = require(Components.Padding)
local Corner = require(Components.Corner)
local Input = require(Components.Input)
local List = require(Components.List)
local Text = require(Components.Text)
local Box = require(Components.Box)

local New = Fusion.New
local Value = Fusion.Value
local Cleanup = Fusion.Cleanup
local Computed = Fusion.Computed
local Children = Fusion.Children
local Spring = Fusion.Spring

type Props = {
	App: { [string]: any },
	Host: string,
	Port: number,
}

local function getValue(setting: Config.Setting, value: any, input: boolean?): string
	if input then
		return value ~= Config:getDefault(setting) and value or ""
	else
		return value ~= "" and value or Config:getDefault(setting)
	end
end

return function(props: Props): { Instance }
	local hostInput = Value(getValue("Host", props.Host, true))
	local portInput = Value(getValue("Port", props.Port, true))

	local hostFocused = Value(false)
	local portFocused = Value(false)

	local connections = {
		Config:onChanged("Host", function(value)
			hostInput:set(getValue("Host", value, true))
			props.App:setHost(getValue("Host", value))
		end),
		Config:onChanged("Port", function(value)
			portInput:set(getValue("Port", value, true))
			props.App:setPort(getValue("Port", value))
		end),
	}

	return {
		List { Spacing = 8 },
		-- Compact Waiting status card
		Box {
			Size = UDim2.fromScale(1, 0),
			BackgroundColor = Theme.Colors.Surface,
			[Children] = {
				Padding { Padding = 8 },
				List { Spacing = 6 },
				Container {
					Size = UDim2.new(1, 0, 0, 22),
					AutomaticSize = Enum.AutomaticSize.None,
					[Children] = {
						New "Frame" {
							AnchorPoint = Vector2.new(0, 0.5),
							Position = UDim2.new(0, 0, 0.5, 0),
							Size = UDim2.fromOffset(8, 8),
							BackgroundColor3 = Theme.Colors.Warning,
							BorderSizePixel = 0,
							[Children] = { Corner { Radius = 4 } },
						},
						Text {
							AnchorPoint = Vector2.new(0, 0.5),
							Position = UDim2.new(0, 14, 0.5, 0),
							Text = "Waiting",
							Font = Theme.Fonts.Bold,
							TextSize = Theme.TextSize.Small,
							Color = Theme.Colors.Warning,
						},
					},
				},
				Text {
					AutomaticSize = Enum.AutomaticSize.XY,
					Size = UDim2.fromScale(1, 0),
					TextWrapped = true,
					TextXAlignment = Enum.TextXAlignment.Left,
					Text = Computed(function(use)
						local msg = use(props.App.statusMessage)
						if type(msg) == "string" and msg ~= "" then
							return msg
						end
						return `Waiting for polaris serve on {props.App.host}:{props.App.port}...`
					end),
					TextSize = 13,
					Font = Theme.Fonts.Mono,
					Color = Theme.Colors.TextDimmed,
				},
			},
		},
		ServerSelector {
			App = props.App,
			CurrentPort = nil,
		},
		Box {
			Size = UDim2.new(1, 0, 0, Theme.CompSizeY.Large),
			AutomaticSize = Enum.AutomaticSize.None,
			BorderColor = Spring(
				Computed(function(use)
					if use(hostFocused) or use(portFocused) then
						return use(Theme.Colors.Brand)
					else
						return use(Theme.Colors.Border)
					end
				end),
				Theme.SpringFastSpeed,
				Theme.SpringDamping
			),
			[Cleanup] = connections,
			[Children] = {
				List {
					Spacing = 4,
					FillDirection = Enum.FillDirection.Horizontal,
					VerticalAlignment = Enum.VerticalAlignment.Center,
				},
				Input {
					Size = UDim2.fromScale(0.75, 1),
					Font = Theme.Fonts.Mono,
					PlaceholderText = Config:getDefault("Host"),
					Text = hostInput,
					Started = function()
						hostFocused:set(true)
					end,
					Changed = function(text)
						hostInput:set(filterHost(text))
					end,
					Finished = function(host)
						hostFocused:set(false)
						props.App:setHost(getValue("Host", host))
					end,
					[Children] = {
						-- The cursor will not be visible when it is all the way at the left because of ClipsDescendants,
						-- so this padding makes sure there's always 1 pixel of space from the left.
						Padding {
							Left = 1,
						},
						New "UIFlexItem" {
							FlexMode = Enum.UIFlexMode.Fill,
						},
					},
				},
				Text {
					AutomaticSize = Enum.AutomaticSize.XY,
					AnchorPoint = Vector2.new(1, 0.5),
					Position = UDim2.fromScale(0, 0.5),
					Text = ":",
					Font = Theme.Fonts.Mono,
					Color = Theme.Colors.TextDimmed,
				},
				Input {
					AutomaticSize = Enum.AutomaticSize.X,
					AnchorPoint = Vector2.new(1, 0),
					Position = UDim2.fromScale(1, 0),
					Size = UDim2.fromScale(0, 1),
					Font = Theme.Fonts.Mono,
					PlaceholderText = Config:getDefault("Port"),
					Text = portInput,
					Started = function()
						portFocused:set(true)
					end,
					Changed = function(text)
						portInput:set(filterPort(text))
					end,
					Finished = function(port)
						portFocused:set(false)
						props.App:setPort(getValue("Port", port))
					end,
				},
				Padding {
					Horizontal = 10,
				},
			},
		},
		Container {
			Size = UDim2.new(1, 0, 0, 26),
			AutomaticSize = Enum.AutomaticSize.None,
			[Children] = {
				List {
					FillDirection = Enum.FillDirection.Horizontal,
					VerticalAlignment = Enum.VerticalAlignment.Center,
					Spacing = 8,
				},
				Checkbox {
					Value = props.App.autoConnect,
					Changed = function(enabled)
						props.App:setAutoConnect(enabled)
					end,
				},
				Text {
					Text = "Auto-connect (2s retry)",
					TextSize = Theme.TextSize.Small,
					Color = Theme.Colors.TextDimmed,
				},
			},
		},
		Container {
			Size = UDim2.fromScale(1, 0),
			[Children] = {
				List {
					FillDirection = Enum.FillDirection.Horizontal,
					HorizontalAlignment = Enum.HorizontalAlignment.Right,
				},
				TextButton {
					Solid = true,
					LayoutOrder = 2,
					Text = "Connect",
					Activated = function()
						props.App:connect()
					end,
				},
				IconButton {
					Glyph = "Settings",
					BackgroundActive = Computed(function(use)
						return use(props.App.settingsWidget) ~= nil
					end),
					Activated = function()
						props.App:settings()
					end,
					LayoutOrder = 1,
				},
				IconButton {
					Glyph = "Help",
					BackgroundActive = Computed(function(use)
						return use(props.App.helpWidget) ~= nil
					end),
					Activated = function()
						props.App:help()
					end,
				},
			},
		},
		SyncLogPanel {
			App = props.App,
		},
	}
end
