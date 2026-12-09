-- Whether the session is idle: smelt is not working, no dialog is open, and
-- the user is not composing a prompt. Policies that act on their own, such as
-- auto-continue and restarting into an upgrade, wait for it.

local M = {}

--- Why the session is not idle, or nil when it is.
---@return string?
function M.busy_reason()
  if smelt.engine.state().turn_active or smelt.work.is_busy() then return "smelt is working" end
  if smelt.prompt.is_modal() then return "a dialog is open" end
  local ok, text = pcall(smelt.prompt.text)
  if ok and (text or ""):match("%S") then return "the prompt has text" end
end

return M
