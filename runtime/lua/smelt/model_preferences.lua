-- Named model preferences, such as the model title or compact runs on. They
-- live in persistent state, so they survive Lua reloads.

local M = {}

local function store() return smelt.state.persistent("model_preferred") end

--- The model key stored for preference `name`, or nil.
function M.get(name)
  return store():get(name)
end

--- Store `key` as the model for preference `name`; nil clears it.
function M.set(name, key)
  store():set(name, key)
end

return M
