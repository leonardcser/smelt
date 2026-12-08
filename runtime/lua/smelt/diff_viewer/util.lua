-- Helpers shared by the /diff viewer modules.

local M = {}

---@class smelt.diff_viewer.Slot
---@field private current? { info: any, job: any }
local Slot = {}
Slot.__index = Slot

-- A slot runs at most one task: a new task replaces the one before, whose
-- result is then dropped. So a late result never covers a newer one.
---@return smelt.diff_viewer.Slot
function M.slot()
  return setmetatable({}, Slot)
end

-- Run `work()` in a task, then `done(...)` with what it returned, unless a
-- newer task or `cancel` replaced it. `info` describes the task until then.
---@param info any
---@param work fun(): ...
---@param done? fun(...)
function Slot:run(info, work, done)
  self:cancel()
  local current = { info = info }
  self.current = current
  current.job = smelt.spawn(function()
    local results = table.pack(work())
    if self.current ~= current then return end
    self.current = nil
    if done then done(table.unpack(results, 1, results.n)) end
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

-- `text` with control characters escaped, safe to draw on one row.
function M.display(text)
  return ((text or ""):gsub("%c", function(c) return string.format("\\x%02x", c:byte()) end))
end

-- The line of Git output worth showing: its first fatal or error line, or
-- else its first line.
function M.summary(text)
  text = tostring(text or "")
  for line in text:gmatch("[^\n]+") do
    local reason = line:match("^%s*fatal:%s*(.+)") or line:match("^%s*error:%s*(.+)")
    if reason then return M.display(reason) end
  end
  local first = text:match("^%s*([^\n]*)") or ""
  return M.display(first ~= "" and first or "git failed")
end

return M
