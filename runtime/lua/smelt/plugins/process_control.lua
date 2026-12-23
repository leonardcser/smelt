-- Ctrl-G: stop waiting for the running commands and agents while they keep
-- running. The bar above the prompt names the key once the wait gets long, or
-- at once while a steer waits for them.

local hints = require("smelt.chrome.hints")

local DESC = "move running commands and agents to background"

smelt.keymap.set("", "<C-g>", function()
  return smelt.process.detach_foreground()
end, { description = DESC })

-- How long the agent waits before the hint shows, unless a steer waits.
local HINT_AFTER_MS = 10000
-- A narrow bar drops the hint before the timer.
local HINT_PRIORITY = 4

-- The key bound to the action, or nil when the user took it away.
local function key_label()
  for _, row in ipairs(smelt.keymap.list()) do
    if row.description == DESC then return smelt.keymap.label(row.chord) end
  end
end

local function steer_waits()
  local first = smelt.prompt.queued()[1]
  return first ~= nil and first.kind == "request"
end

if smelt.frontend.is_interactive() then
  smelt.prompt.top:add_builtin("background", {
    signals = { "work_foreground_count", "prompt_queue_revision" },
    render = function(ctx)
      local count = smelt.signal.get("work_foreground_count") or 0
      if count == 0 then return nil end
      local left = HINT_AFTER_MS - (smelt.signal.get("work_foreground_elapsed_ms") or 0)
      if left > 0 and not steer_waits() then
        ctx.invalidate_after(left)
        return nil
      end
      local key = key_label()
      if not key then return nil end
      local label = count > 1 and "background " .. count or "background"
      return { runs = hints.runs({ key, label }), priority = HINT_PRIORITY, separated = true, selectable = false }
    end,
  })
end
