-- Quitting asks the user twice when a check of `smelt.quit_check` or
-- `smelt.unsaved_check` has a reason.
local lifecycle = __smelt_internal.lifecycle

-- A second request within this window quits.
local CONFIRM_MS = 5000
local armed_until = 0

-- Whether the next request quits. Ctrl+C then quits during a turn too, instead
-- of stopping the turn.
function lifecycle.quit_armed()
  return smelt.time.monotonic_ms() < armed_until
end

-- Whoever sends a message goes on with the session.
smelt.events.on("prompt_submit", function() armed_until = 0 end)

-- Whether the user's request to quit goes through.
function lifecycle.confirm_quit()
  if lifecycle.quit_armed() then return true end
  local reasons = lifecycle.quit_reasons()
  if #reasons == 0 then return true end
  armed_until = smelt.time.monotonic_ms() + CONFIRM_MS
  reasons[#reasons + 1] = "ctrl+c again to quit"
  local glyphs = require("smelt.chrome.glyphs")
  smelt.notify.warn(table.concat(reasons, " " .. glyphs.sep .. " "))
  return false
end
