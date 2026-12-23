-- `O` in the transcript: open the full output of the block under the cursor.
-- The transcript previews long output; this opens all of it in a read-only
-- view: a tool call's result or an agent's report, a shell command's
-- output, or what a background job or agent delivered.
-- Disable via `smelt.builtins.disable({ plugins = { "output_view" } })`.

local glyphs = require("smelt.chrome.glyphs")

local M = {}
local TARGET = smelt.ui.declare("output", { host = "viewer", panels = { "body" } })

smelt.keymap.scope("output", {
  description = "Output viewer",
  extends = "dialog.view",
  actions = { copy = "Copy the whole output" },
  keys = { { "n", "y", "copy" } },
})

local function line_count(text)
  local n = smelt.text.line_count(text or "")
  return n == 1 and "1 line" or (n .. " lines")
end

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
    kind = "view", placement = "page",
    title = "output " .. glyphs.crumb .. " " .. (output.title or "block"),
    context = line_count(output.text),
    hints = { { action = "copy" }, { "f1", "keys" } },
    panels = { { function(ctx)
      local buf = smelt.buf.new({ readonly = true, mode = ctx.data.mode })
      buf:set_source(ctx.data.text)
      return smelt.ui.text({ buf = buf, interactive = true }):configure({ hide_cursor = true })
    end, name = "body" } },
    scope = "output",
    actions = {
      copy = function()
        smelt.clipboard.write(output.text or "")
        smelt.notify.success("output copied", "output")
      end,
    },
  })
  return true
end

smelt.keymap.set("n", "O", function()
  if not smelt.transcript.win:focused() then return false end
  M.open()
end, { description = "open the full output of the block under the cursor" })

return M
