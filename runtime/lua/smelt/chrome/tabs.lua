-- Tabs in a surface's title: pills, the shown one raised.

local M = {}

local MUTED = { fg = "Comment" }
local CURRENT = { bg = "SmeltRaisedBg", bold = true }

-- The pills of `tabs`, `{ { name, title }, ... }`, cut to `room` cells: tabs
-- other than `current` shrink to their first letter, then drop. Returns the
-- spans, the cells each tab covers (for `M.at`) and the width.
function M.spans(tabs, current, room)
  for _, mode in ipairs({ "full", "letters", "current" }) do
    local parts, ranges, x = {}, {}, 0
    for _, tab in ipairs(tabs) do
      local is_current = tab.name == current
      if mode ~= "current" or is_current then
        local label = (mode == "letters" and not is_current) and tab.title:match(utf8.charpattern) or tab.title
        local text = " " .. label .. " "
        local width = smelt.text.width(text)
        parts[#parts + 1] = { text = text, style = is_current and CURRENT or MUTED }
        ranges[#ranges + 1] = { first = x, last = x + width - 1, name = tab.name }
        x = x + width
      end
    end
    if x <= room or mode == "current" then return parts, ranges, x end
  end
end

-- The name of the range cell `x` falls in, or nil.
function M.at(ranges, x)
  for _, range in ipairs(ranges) do
    if x >= range.first and x <= range.last then return range.name end
  end
end

return M
