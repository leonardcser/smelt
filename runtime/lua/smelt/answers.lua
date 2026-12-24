-- How answers to `ask_user_question` read.

local M = {}

-- The picked labels and the user's own text, as one list.
function M.plain(selected, other)
  local parts = {}
  for _, label in ipairs(selected or {}) do parts[#parts + 1] = label end
  parts[#parts + 1] = other
  return table.concat(parts, ", ")
end

-- The same, marked when the user wrote some of it.
function M.text(selected, other)
  local text = M.plain(selected, other)
  return other and "other: " .. text or text
end

return M
