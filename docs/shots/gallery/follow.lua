-- Watch the agent write: `/follow` shows each file it edits beside the conversation, the moment the
-- edit lands. A file you pinned, focused or changed yourself stays.
local editor = require("smelt.editor")
local shown, following

local function show(event)
  local path = event.args.file_path
  if event.is_error or not path or (event.tool ~= "edit_file" and event.tool ~= "write_file") then return end
  local pinned = editor.pinned()
  if pinned and (pinned ~= shown or pinned:focused() or pinned:dirty()) then return end
  shown = editor.open(path, { placement = "right", mode = "view", focus = false })
end

smelt.cmd.register("follow", function()
  if following then
    following:remove()
    following = nil
  else
    following = smelt.events.on("tool_end", show)
  end
  smelt.notify.info(following and "following file edits" or "no longer following file edits")
end, { description = "follow the agent's edits beside the conversation", busy = "run" })
