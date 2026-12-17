assert(game:GetEngineFeature("StudioPluginAuthoringApi"), "Studio plugin authoring API unavailable")
local debugService = game:GetService("PluginDebugService")
local logs = game:GetService("LogService")
local id = "user_WSync.rbxm"
local since = DateTime.now().UnixTimestampMillis / 1000
local loaded = debugService:FindFirstChild(id) ~= nil
if loaded and discard then
	debugService:DiscardPluginAsync(id)
elseif loaded then
	-- Only rerun the active working copy. Never discard unsaved plugin edits.
	debugService:ReloadPluginAsync(id)
else
	debugService:DebugPluginAsync(id)
end
task.wait(1)
local problems = {}
for _, entry in logs:GetLogHistory() do
	if entry.timestamp >= since and (entry.messageType == Enum.MessageType.MessageError
		or entry.messageType == Enum.MessageType.MessageWarning) then
		table.insert(problems, entry.message)
	end
end
return {
	plugin = id,
	source = if loaded and not discard then "working copy" else "installed file",
	recentWarningsAndErrors = problems,
}
