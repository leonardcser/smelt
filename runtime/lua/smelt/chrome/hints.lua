-- Key hints: `{ key, label }` pairs a surface lists for its main actions.
-- The focused surface shows them on the right of the statusline. `f1` or
-- `?` opens the full list.

local M = {}

function M.resolve(items, scope)
  if type(items) == "function" then items = items() end
  local list = {}
  for _, item in ipairs(items or {}) do
    if item.action then
      local chord = smelt.keymap.key_for(item.scope or scope or "dialog", item.action, item.mode or "n")
      if chord then list[#list + 1] = { smelt.keymap.label(chord), item.label or item.action } end
    else
      list[#list + 1] = item
    end
  end
  return list
end

-- The styled runs of one `{ key, label }` hint.
function M.runs(hint)
  return {
    { text = hint[1], style = { fg = false, bold = true } },
    { text = " " .. hint[2], style = { fg = "Comment" } },
  }
end

-- The hints of the focused surfaces, newest on top.
local stack = {}

-- Redraw the hints after state that a hints function reads changes.
function M.refresh()
  if smelt.statusline then smelt.statusline:invalidate() end
end

-- Show `hints` (a list or a function returning one) on the statusline until
-- the returned function is called.
function M.push(hints, scope)
  local entry = { hints = hints, scope = scope }
  stack[#stack + 1] = entry
  M.refresh()
  return function()
    for i = #stack, 1, -1 do
      if stack[i] == entry then table.remove(stack, i) end
    end
    M.refresh()
  end
end

-- The hints the statusline shows now, if any.
function M.current()
  local top = stack[#stack]
  if not top then return nil end
  local hints = M.resolve(top.hints, top.scope)
  if #hints > 0 then return hints end
end

return M
