local Polaris = script:FindFirstAncestor("Polaris")
local App = Polaris.App
local Components = App.Components

local Fusion = require(Polaris.Packages.Fusion)

local Theme = require(App.Theme)
local Types = require(Polaris.Types)

local Container = require(Components.Container)
local Padding = require(Components.Padding)
local Corner = require(Components.Corner)
local TextButton = require(Components.TextButton)
local Text = require(Components.Text)
local List = require(Components.List)
local Box = require(Components.Box)

local New = Fusion.New
local Value = Fusion.Value
local Computed = Fusion.Computed
local Children = Fusion.Children
local ForValues = Fusion.ForValues
local OnEvent = Fusion.OnEvent
local peek = Fusion.peek
local cleanup = Fusion.cleanup

type Props = {
	App: { [string]: any },
	CurrentPort: number?,
}

return function(props: Props): Frame
	local isExpanded = Value(false)

	return Box {
		Size = UDim2.fromScale(1, 0),
		BackgroundColor = Theme.Colors.Surface,
		[Children] = {
			Padding { Padding = 8 },
			List { Spacing = 6 },
			Container {
				Size = UDim2.new(1, 0, 0, 24),
				AutomaticSize = Enum.AutomaticSize.None,
				[Children] = {
					Text {
						Size = UDim2.new(0.65, 0, 1, 0),
						Text = Computed(function(use)
							local servers = use(props.App.discoveredServers)
							if #servers == 0 then
								return "Servers (8000-8010): none"
							end
							return `Active Servers ({#servers})`
						end),
						Font = Theme.Fonts.Bold,
						TextSize = Theme.TextSize.Small,
						Color = Theme.Colors.TextDimmed,
						TextYAlignment = Enum.TextYAlignment.Center,
					},
					TextButton {
						AnchorPoint = Vector2.new(1, 0.5),
						Position = UDim2.fromScale(1, 0.5),
						Size = UDim2.fromOffset(58, 22),
						Text = Computed(function(use)
							return if use(props.App.isScanning) then "..." else "Scan"
						end),
						TextSize = Theme.TextSize.Small,
						Activated = function()
							props.App:scanPorts(true)
						end,
					},
				},
			},
			-- Dropdown header showing currently selected active server + Switch action
			Container {
				Size = UDim2.new(1, 0, 0, 28),
				AutomaticSize = Enum.AutomaticSize.None,
				Visible = Computed(function(use)
					return #use(props.App.discoveredServers) > 0
				end),
				[Children] = {
					New "TextButton" {
						Size = UDim2.new(1, -68, 1, 0),
						BackgroundColor3 = Theme.Colors.ActiveBackground,
						BorderSizePixel = 0,
						AutoButtonColor = true,
						FontFace = Theme.Fonts.Mono,
						TextSize = 13,
						TextColor3 = Theme.Colors.Text,
						TextXAlignment = Enum.TextXAlignment.Left,
						TextTruncate = Enum.TextTruncate.AtEnd,
						Text = Computed(function(use)
							local servers = use(props.App.discoveredServers)
							local selPort = use(props.App.selectedPort)
							local arrow = if use(isExpanded) then "▲ " else "▼ "
							for _, srv in servers do
								if srv.port == selPort then
									return arrow .. srv.label
								end
							end
							if #servers > 0 then
								return arrow .. servers[1].label
							end
							return arrow .. "Select project"
						end),
						[OnEvent "Activated"] = function()
							isExpanded:set(not peek(isExpanded))
						end,
						[Children] = {
							Corner { Radius = 6 },
							Padding { Horizontal = 8 },
						},
					},
					TextButton {
						AnchorPoint = Vector2.new(1, 0.5),
						Position = UDim2.fromScale(1, 0.5),
						Size = UDim2.fromOffset(62, 28),
						Solid = true,
						Text = "Switch",
						TextSize = Theme.TextSize.Small,
						Activated = function()
							isExpanded:set(false)
							local selPort = peek(props.App.selectedPort)
							local servers = peek(props.App.discoveredServers)
							local targetPort = selPort
							if not targetPort and #servers > 0 then
								targetPort = servers[1].port
							end
							if targetPort then
								props.App:switchServer(targetPort)
							end
						end,
					},
				},
			},
			-- Expanded dropdown list of discovered active projects (8000..8010)
			Container {
				Size = UDim2.fromScale(1, 0),
				Visible = Computed(function(use)
					return use(isExpanded) and #use(props.App.discoveredServers) > 0
				end),
				[Children] = {
					List { Spacing = 3 },
					ForValues(props.App.discoveredServers, function(_, server: Types.DiscoveredServer)
						local isSelected = Computed(function(use)
							return use(props.App.selectedPort) == server.port
						end)
						local isCurrent = props.CurrentPort == server.port

						return New "TextButton" {
							Size = UDim2.new(1, 0, 0, 24),
							BackgroundColor3 = Computed(function(use)
								if use(isSelected) then
									return use(Theme.Colors.Brand)
								end
								return use(Theme.Colors.Background)
							end),
							BorderSizePixel = 0,
							AutoButtonColor = true,
							FontFace = Theme.Fonts.Mono,
							TextSize = 13,
							TextColor3 = Computed(function(use)
								if use(isSelected) then
									return use(Theme.Colors.TextBranded)
								end
								return use(Theme.Colors.Text)
							end),
							TextXAlignment = Enum.TextXAlignment.Left,
							TextTruncate = Enum.TextTruncate.AtEnd,
							Text = (if server.isBoundMatch then "* " else "")
								.. server.label
								.. (if isCurrent then " (current)" elseif server.occupied then " [in use]" else ""),
							[OnEvent "Activated"] = function()
								props.App.selectedPort:set(server.port)
								isExpanded:set(false)
							end,
							[Children] = {
								Corner { Radius = 5 },
								Padding { Horizontal = 8 },
							},
						}
					end, cleanup),
				},
			},
		},
	}
end
