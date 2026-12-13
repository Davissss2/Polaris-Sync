--!strict
local ChangeHistoryService = game:GetService("ChangeHistoryService")

local setWaypoint = require(script.Parent.setWaypoint)

local recording = {}

-- Wraps a mutation batch in a single atomic Studio ChangeHistory recording so
-- one Ctrl+Z undoes the whole sync/exec/edit cleanly (with optional rollback).
function recording.run(name: string, fn: () -> (), rollback: boolean?): (boolean, any)
	local recOk, recId = pcall(function()
		return ChangeHistoryService:TryBeginRecording(name)
	end)

	local hasRecording = recOk and type(recId) == "string" and recId ~= ""
	if not hasRecording and not rollback then
		setWaypoint(name)
	end

	local capturedErr: any = nil
	local ok = xpcall(fn, function(err)
		capturedErr = err
		return err
	end)

	if hasRecording then
		pcall(function()
			local op = if rollback or not ok
				then Enum.FinishRecordingOperation.Cancel
				else Enum.FinishRecordingOperation.Commit
			ChangeHistoryService:FinishRecording(recId :: string, op)
		end)
	elseif not rollback then
		setWaypoint(name)
	end

	return ok, capturedErr
end

return recording
