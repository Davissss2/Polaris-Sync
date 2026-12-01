local Polaris = script:FindFirstAncestor("Polaris")
local App = Polaris.App
local Components = App.Components

local Fusion = require(Polaris.Packages.Fusion)

local Theme = require(App.Theme)
local Types = require(Polaris.Types)

local Container = require(Components.Container)
local Padding = require(Components.Padding)
local Text = require(Components.Text)
local List = require(Components.List)
local Box = require(Components.Box)

local Computed = Fusion.Computed
local Children = Fusion.Children
local ForValues = Fusion.ForValues
local cleanup = Fusion.cleanup

type Props = {
	App: { [string]: any },
}

return function(props: Props): Frame
	return Box {
		Size = UDim2.fromScale(1, 0),
		BackgroundColor = Theme.Colors.Surface,
		[Children] = {
			Padding { Padding = 8 },
			List { Spacing = 4 },
			Text {
				Size = UDim2.new(1, 0, 0, 18),
				Text = "Recent Sync",
				Font = Theme.Fonts.Bold,
				TextSize = Theme.TextSize.Small,
				Color = Theme.Colors.TextDimmed,
			},
			Text {
				Size = UDim2.new(1, 0, 0, 18),
				Visible = Computed(function(use)
					return #use(props.App.syncLog) == 0
				end),
				Text = "No files synced yet",
				Font = Theme.Fonts.Mono,
				TextSize = 13,
				Color = Theme.Colors.TextDimmed,
			},
			Container {
				Size = UDim2.fromScale(1, 0),
				Visible = Computed(function(use)
					return #use(props.App.syncLog) > 0
				end),
				[Children] = {
					List { Spacing = 2 },
					ForValues(props.App.syncLog, function(_, entry: Types.SyncLogEntry)
						return Text {
							Size = UDim2.new(1, 0, 0, 16),
							Text = `{entry.time} {entry.dir} {entry.text}`,
							Font = Theme.Fonts.Mono,
							TextSize = 12,
							Color = Theme.Colors.Text,
							TextTruncate = Enum.TextTruncate.AtEnd,
							TextXAlignment = Enum.TextXAlignment.Left,
						}
					end, cleanup),
				},
			},
		},
	}
end
