-- Helpers shared by the /diff viewer modules.

local M = {}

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
