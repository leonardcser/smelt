-- Match a field at a time. The same query supplies ranking and paint, so
-- a name cannot borrow letters from its description or another label.
local M = {}

function M.labels(query)
  if query ~= "" then return __smelt_internal.fuzzy.labels(query) end
end

-- Keep catalog order within a rank. Positive ranks are names, zero and
-- below are fallbacks. nil excludes the item.
function M.ranked(items, score, anchor)
  local groups, low, high = {}, 0, 0
  for _, item in ipairs(items) do
    local rank = score(item)
    if rank then
      if not groups[rank] then
        groups[rank] = {}
        low, high = math.min(low, rank), math.max(high, rank)
      end
      table.insert(groups[rank], item)
    end
  end
  local rows = {}
  for i = high, low, -1 do
    local group = groups[i]
    if group then table.move(group, 1, #group, #rows + 1, rows) end
  end
  if anchor == "bottom" then
    for i = 1, #rows // 2 do
      local j = #rows + 1 - i
      rows[i], rows[j] = rows[j], rows[i]
    end
  end
  return rows
end

-- Descriptions are a literal fallback, never part of a name match.
function M.named(items, query, names_only)
  local match = M.labels(query)
  if not match then return { items = query == "" and table.move(items, 1, #items, 1, {}) or {} } end
  local descriptions = {}
  local rows = M.ranked(items, function(item)
    local score = match.rank(item.label, true)
    if score > 0 then return score end
    if not names_only and item.description and match.literal(item.description) then
      descriptions[item] = true
      return 0
    end
    if item.current and query == "current" then return 0 end
  end)
  return {
    items = rows,
    _render = function(item)
      local row = {}
      for k, v in pairs(item) do row[k] = v end
      if descriptions[item] then row.highlight_description = match.label else row.highlight = match.name end
      return row
    end,
  }
end

function M.commands(query, slash)
  local items = {}
  local accent = slash and { fg = "SmeltAccent" } or nil
  for _, cmd in ipairs(smelt.cmd.list()) do
    if not cmd.hidden then
      items[#items + 1] = { label = cmd.name, description = cmd.desc, prefix_style = accent, label_style = accent }
    end
  end
  -- Ex completes names only. Slash commands can also be discovered by description.
  return M.named(items, query, not slash)
end

function M.history(query) return __smelt_internal.fuzzy.words(query, false) end
function M.path(query) return __smelt_internal.fuzzy.words(query, true) end

return M
