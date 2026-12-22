local plugin = script:FindFirstAncestorWhichIsA("Plugin")
local Studio = settings().Studio
local WSync = script:FindFirstAncestor("WSync")
local Fusion = require(WSync.Packages.Fusion)

-- The dock paints its own background. Only controls and status marks need
-- our palette. Inset controls that expose the base use Studio's live color.
local palette = {
	ActiveBackground = { "2B2B2E", "FFFFFF" },
	Hover = { "39393C", "E5E5E7" },
	Border = { "424246", "D0CFD3" },
	Text = { "F2F2F3", "212123" },
	TextDimmed = { "B7B7BE", "56565B" },
	TextBranded = { "FFFFFF", "FFFFFF" },
	Brand = { "7744CD", "7139C5" },
	DangerFill = { "C82C36", "BB272E" },
	Accent = { "C09AFF", "6834B4" },
	Selected = { "372D45", "F2EAFF" },
	Success = { "62D8A6", "08794F" },
	Warning = { "F7C17D", "895510" },
	Error = { "FF939C", "B42643" },
}

local colors = { Background = Fusion.Value(Color3.new()), Diff = {} }
for key in palette do
	colors[key] = Fusion.Value(Color3.new())
end

local Theme = {
	Colors = colors,
	Fonts = {
		Regular = Font.fromEnum(Enum.Font.BuilderSans),
		Medium = Font.fromEnum(Enum.Font.BuilderSansMedium),
		Bold = Font.fromEnum(Enum.Font.BuilderSansBold),
		Italic = Font.fromName("BuilderSans", Enum.FontWeight.Regular, Enum.FontStyle.Italic),
		Mono = Font.fromEnum(Enum.Font.RobotoMono),
		MonoBold = Font.fromName("RobotoMono", Enum.FontWeight.Bold),
		Enums = {
			Regular = Enum.Font.BuilderSans,
			Bold = Enum.Font.BuilderSansBold,
			Italic = Enum.Font.BuilderSans,
			Mono = Enum.Font.RobotoMono,
			MonoBold = Enum.Font.RobotoMono,
		},
	},
	BorderThickness = 1,
	CornerRadius = 8,
	ListSpacing = 12,
	WidgetPadding = 16,
	Padding = 10,
	TextSize = { Title = 20, Large = 16, Medium = 15, Small = 14, Caption = 13 },
	CompSizeY = { Large = 40, Medium = 32, Small = 28 },
	SpringSpeed = 30,
	SpringFastSpeed = 52,
	SpringDamping = 1,
	IsDark = Fusion.Value(true),
}

local function updateTheme()
	local background = Studio.Theme:GetColor(Enum.StudioStyleGuideColor.MainBackground)
	colors.Background:set(background)
	local _, _, brightness = background:ToHSV()
	local dark = brightness <= 0.6
	Theme.IsDark:set(dark)
	for key, pair in palette do
		colors[key]:set(Color3.fromHex(pair[if dark then 1 else 2]))
	end
	-- Diff strings are formatted as rich text and need concrete Color3s.
	colors.Diff.Add = Fusion.peek(colors.Success)
	colors.Diff.Remove = Fusion.peek(colors.Error)
	colors.Diff.Update = Fusion.peek(colors.Accent)
end

updateTheme()
local connection = Studio.ThemeChanged:Connect(updateTheme)
plugin.Unloading:Once(function()
	connection:Disconnect()
end)

return Theme
