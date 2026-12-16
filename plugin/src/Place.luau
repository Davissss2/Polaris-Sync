--!strict
local MarketPlaceService = game:GetService("MarketplaceService")
local RunService = game:GetService("RunService")

local name = game.Name
local isFile = (name:find(".rbxl") or name:find(".rbxlx")) ~= nil

-- Never block Playtest (Server/Client DM) startup on a synchronous MarketplaceService
-- network round-trip; on heavy Team Create places it can stall Client bridge boot.
if not isFile and not RunService:IsRunning() and game.PlaceId ~= 0 then
	pcall(function()
		name = MarketPlaceService:GetProductInfo(game.PlaceId).Name
	end)
end

return {
	Name = name,
	IsFile = isFile,
	Version = game.PlaceVersion,
}
