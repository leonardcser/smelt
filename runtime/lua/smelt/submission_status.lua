-- How submitted work stands, in the words that agents of a backend use too.
local PENDING = { queued = "queued", preparing = "running", running = "running" }

-- The status of a submission from its `Receipt:state()`, and whether it ended.
-- One that its session no longer knows counts as failed.
---@param state? table
---@return "queued"|"running"|"completed"|"failed"|"cancelled", boolean
return function(state)
  if not state then return "failed", true end
  if PENDING[state.state] then return PENDING[state.state], false end
  if state.state == "complete" then return "completed", true end
  local cancelled = state.state == "withdrawn" or type(state.error) == "table" and state.error.kind == "cancelled"
  return cancelled and "cancelled" or "failed", true
end
