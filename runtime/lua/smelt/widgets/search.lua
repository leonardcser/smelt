-- Matching for every filtered list. A finder maps text to the sorted,
-- disjoint byte ranges `{ start, stop }` (0-based, `stop` exclusive) it
-- matched, covering whole graphemes. A page is what a filter returns for one
-- query: `{ items, indices?, highlight? }`. `indices` maps rows back to
-- the candidates when they were reordered, and `highlight` holds the
-- `label` and `description` finders that explain why a row is listed.
-- Pages are read-only: `items` may be the caller's own list.
local M = {}

-- A query for names and short text, or nil when empty. `rank(text, name)`
-- scores a field (0 for no match), `literal(text)` tests a plain hit, and
-- `text` and `name` find hits; names also match by their initials.
function M.names(query)
  if query ~= "" then return __smelt_internal.fuzzy.labels(query) end
end

-- Keep catalog order within a rank. Positive ranks are names, zero and
-- below are fallbacks. nil excludes the item.
function M.ranked(items, score, anchor)
  local groups, low, high = {}, 0, 0
  for i, item in ipairs(items) do
    local rank = score(item)
    if rank then
      if not groups[rank] then
        groups[rank] = {}
        low, high = math.min(low, rank), math.max(high, rank)
      end
      table.insert(groups[rank], i)
    end
  end
  local indices = {}
  for i = high, low, -1 do
    local group = groups[i]
    if group then table.move(group, 1, #group, #indices + 1, indices) end
  end
  if anchor == "bottom" then
    for i = 1, #indices // 2 do
      local j = #indices + 1 - i
      indices[i], indices[j] = indices[j], indices[i]
    end
  end
  local rows = {}
  for i, index in ipairs(indices) do rows[i] = items[index] end
  return rows, indices
end

-- Rank items by label, then by a plain hit in their description or
-- `search_terms`, which never outranks a name. `names_only` skips both.
function M.named(items, query, names_only)
  local match = M.names(query)
  -- Without a query, keep the caller's list, which may load rows lazily.
  if not match then return { items = items } end
  local rows, indices = M.ranked(items, function(item)
    if type(item) == "string" then item = { label = item } end
    local score = match.rank(item.label, true)
    if score > 0 then return score end
    if names_only then return end
    if item.description and match.literal(item.description) then return 0 end
    if item.search_terms and match.literal(item.search_terms) then return 0 end
    if item.current and query == "current" then return 0 end
  end)
  return {
    items = rows, indices = indices,
    highlight = { label = match.name, description = not names_only and match.text or nil },
  }
end

function M.commands(query, slash)
  local items = {}
  local accent = slash and { fg = "SmeltAccent" } or nil
  for _, cmd in ipairs(smelt.cmd.list()) do
    if not cmd.hidden then
      items[#items + 1] = { label = cmd.name, description = cmd.description, prefix_style = accent, label_style = accent }
    end
  end
  -- Ex completes names only. Slash commands can also be discovered by description.
  return M.named(items, query, not slash)
end

-- Finders for prose and paths: words in any order, then a shorthand or,
-- for paths, the one component a fuzzy query matched.
function M.history(query) return __smelt_internal.fuzzy.words(query, false) end
function M.path(query) return __smelt_internal.fuzzy.words(query, true) end

return M
