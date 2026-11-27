local Polaris = script:FindFirstAncestor("Polaris")
local App = Polaris.App
local Components = App.Components

local Fusion = require(Polaris.Packages.Fusion)

local Theme = require(App.Theme)

local TextButton = require(Components.TextButton)
local Spinner = require(Components.Spinner)
local Padding = require(Components.Padding)
local Text = require(Components.Text)
local List = require(Components.List)
local Box = require(Components.Box)

local Children = Fusion.Children

type Props = {
	App: { [string]: any },
}

return function(props: Props): { Instance }
	local target = `{props.App.host}:{props.App.port}`

	return {
		List {
			HorizontalAlignment = Enum.HorizontalAlignment.Right,
		},
		Box {
			Size = UDim2.new(1, 0, 0, Theme.CompSizeY.Large * 1.9),
			[Children] = {
				List {
					HorizontalAlignment = Enum.HorizontalAlignment.Center,
					VerticalAlignment = Enum.VerticalAlignment.Center,
					Spacing = 6,
				},
				Padding {
					Padding = 8,
				},
				Spinner {},
				Text {
					AutomaticSize = Enum.AutomaticSize.XY,
					Text = `Connecting to {target}...`,
					Font = Theme.Fonts.Mono,
					TextSize = Theme.TextSize.Small,
					Color = Theme.Colors.TextDimmed,
				},
			},
		},
		TextButton {
			Text = "Cancel",
			Activated = function()
				props.App:disconnect(true)
				props.App:home()
			end,
		},
	}
end
