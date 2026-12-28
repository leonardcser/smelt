-- Helpers shared by the /diff viewer modules.

local display = require("smelt.widgets.spans").display

local M = {}

-- The line of Git output worth showing: its first fatal or error line, or
-- else its first line.
function M.summary(text)
  text = tostring(text or "")
  for line in text:gmatch("[^\n]+") do
    local reason = line:match("^%s*fatal:%s*(.+)") or line:match("^%s*error:%s*(.+)")
    if reason then return display(reason) end
  end
  local first = text:match("^%s*([^\n]*)") or ""
  return display(first ~= "" and first or "git failed")
end

return M
