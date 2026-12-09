-- Helpers for skill-backed Lua commands.

local M = {}

-- The body of skill `name` without its `<skill>` wrapper, or `nil, err`.
function M.body(name)
  local content, err = smelt.skills.content(name)
  if not content then return nil, err end
  content = content:gsub('^<skill name="[^"]+">\n?', '')
  content = content:gsub('\n?</skill>%s*$', '')
  return content
end

return M
