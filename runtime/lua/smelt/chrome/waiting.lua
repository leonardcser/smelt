-- The notice that a dialog of the agent waits until the user is free for it.

local glyphs = require("smelt.chrome.glyphs")

local M = {}

-- The styled runs of the notice, or nil when nothing waits.
function M.runs()
  if not smelt.signal.get("pending_interaction") then return nil end
  local mark, style = glyphs.status("waiting")
  return {
    { text = mark, style = style, selectable = false },
    { text = " waiting for you", style = { fg = false } },
  }
end

-- Whether a view is open, which can hide the prompt and the notice on it.
function M.covered()
  return __smelt_internal.prompt.__dialog_open()
end

return M
