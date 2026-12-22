-- A slot runs at most one task: a new task replaces the one before, whose
-- result is then dropped. So a late result never covers a newer one.

---@class smelt.Slot
---@field private current? { info: any, job: any }
local Slot = {}
Slot.__index = Slot

local M = {}

---@return smelt.Slot
function M.new()
  return setmetatable({}, Slot)
end

-- Run `work()` in a task, then `done(...)` with what it returned, unless a
-- newer task or `cancel` replaced it. `info` describes the task until then.
-- An error in `work` ends the task as any task's error does.
---@param info any
---@param work fun(): ...
---@param done? fun(...)
function Slot:run(info, work, done)
  self:cancel()
  local current = { info = info }
  self.current = current
  current.job = smelt.spawn(function()
    local results = table.pack(pcall(work))
    if self.current ~= current then return end
    self.current = nil
    if not results[1] then error(results[2], 0) end
    if done then done(table.unpack(results, 2, results.n)) end
  end)
end

function Slot:cancel()
  local current = self.current
  self.current = nil
  if current and current.job then current.job:remove() end
end

-- The `info` of the running task, or nil when idle.
function Slot:info()
  return self.current and self.current.info
end

return M
