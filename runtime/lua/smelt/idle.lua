-- Whether the session is idle: smelt is not working, and the user has neither
-- a dialog open nor a prompt they compose. Policies that act on their own, such
-- as auto-continue, wait for it.

local M = {}

--- What occupies smelt, or nil while it waits for the user.
---@return string?
function M.working_reason()
  if smelt.engine.state().turn_active or smelt.work.is_busy() then return "smelt is working" end
end

--- Why the session is not idle, or nil when it is.
---@return string?
function M.busy_reason()
  return M.working_reason() or __smelt_internal.viewers.holds()
end

return M
