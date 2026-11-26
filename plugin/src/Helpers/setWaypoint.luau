local ChangeHistoryService = game:GetService("ChangeHistoryService")

return function(action: string, name: string?)
	name = name and ` "{name}"` or ""
	local label = `Polaris: {action}{name} [{DateTime.now():FormatLocalTime("LTS", "en-us")}]`

	-- ChangeHistoryService:SetWaypoint can fail in some Team Create states; wrap safely
	pcall(function()
		ChangeHistoryService:SetWaypoint(label)
	end)
end
