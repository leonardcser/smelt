-- `O` in the transcript: open the full output of the block under the cursor.
-- The transcript previews long output; this opens all of it in a read-only
-- dialog: a tool call's result or an agent's report, a shell command's
-- output, or what a background job or agent delivered.
-- Disable via `smelt.builtins.disable({ plugins = { "output_view" } })`.

local M = {}
local TARGET = smelt.ui.declare("output", { host = "viewer", panels = { "body" } })

--- Open the complete output of the transcript block at display row `row`, or
--- under the transcript cursor without one. Returns false when the block has
--- no output.
---@param row integer?
---@return boolean
function M.open(row)
  local output = smelt.transcript.output_at_row(row)
  if not output then return false end
  smelt.ui.show({
    name = TARGET, data = output,
    title = output.title,
    max_height = "80%",
    panels = { { function(ctx)
      local buf = smelt.buf.new({ readonly = true, mode = ctx.data.mode })
      buf:set_source(ctx.data.text)
      return smelt.ui.text({ buf = buf, interactive = true })
    end, name = "body" } },
    scope = "dialog.viewer",
  })
  return true
end

smelt.keymap.set("n", "O", function()
  if not smelt.transcript.win:focused() then return false end
  M.open()
end, { desc = "open the full output of the block under the cursor" })

return M
