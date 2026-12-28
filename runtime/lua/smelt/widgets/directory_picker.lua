-- Pick a directory from the prompt. Typing fuzzy-finds directories below
-- `smelt.settings.directory_roots`; a query that starts with `/`, `~` or `..`
-- lists that directory instead, so any path stays reachable. Tab steps into a
-- row.

local M = {}
local file_row = require("smelt.widgets.file_row")
local paths = require("smelt.completers.paths")
local search = require("smelt.widgets.search")
local spans = require("smelt.widgets.spans")

local function row(path)
  return { path = path, label = (spans.path(path):gsub("/*$", "/")), kind = "dir" }
end

-- Directories matching `query` below every root, best first, whether more may
-- come, why a root could not be read, and the earlier query that some of them
-- match meanwhile.
local function find(source, query, limit)
  local found, seen, loading, problem, answers = {}, {}, false, nil, nil
  for _, root in ipairs(smelt.settings.directory_roots) do
    local cwd = smelt.path.resolve(smelt.path.expand(root))
    local result = smelt.files.search(query, { cwd = cwd, source = source, limit = limit })
    local pending = result.scanning or result.searching
    loading = loading or pending
    answers = answers or result.answers
    if not pending and not result.ready then problem = problem or (root .. ": " .. (result.message or "cannot read")) end
    for _, item in ipairs(result.items) do
      local path = smelt.path.join(item.root, item.path)
      -- Overlapping roots find a directory twice.
      if seen[path] then
        seen[path].score = math.max(seen[path].score, item.score)
      else
        seen[path] = { path = path, score = item.score }
        found[#found + 1] = seen[path]
      end
    end
  end
  table.sort(found, function(a, b)
    if a.score ~= b.score then return a.score > b.score end
    return a.path < b.path
  end)
  return found, loading, problem, answers
end

function M.matches(source, exclude, query, limit)
  local dir, name = paths.split(query)
  local rows, loading, problem, answers
  if dir then
    rows, problem = paths.browse(dir, name, limit, "dir")
  else
    rows, loading, problem, answers = find(source, query, limit)
  end
  local items = {}
  for _, item in ipairs(rows or {}) do
    if not exclude[item.path] then items[#items + 1] = row(item.path) end
    if #items == limit then break end
  end
  return {
    items = items, highlight = { label = search.path(name or query) }, searching = loading or false,
    answers = answers,
    message = loading and "finding directories…" or problem or "no match; type a path such as ~/ or ../",
  }
end

-- Yield for a directory and return its absolute path, or nil when dismissed.
function M.pick(spec)
  local function provider(query, limit) return M.matches(spec.source, spec.exclude, query, limit) end
  local stepped = false
  while true do
    local result = smelt.picker.new({
      name = spec.name, placement = "prompt_docked", provider = provider,
      render = file_row.row,
    }):wait()
    if result and result.action == "enter" then return result.item.path end
    if not result then
      -- Each step replaced the prompt text, so there is no draft to restore.
      if stepped then smelt.prompt.set_text("") end
      return nil
    end
    stepped = true
    smelt.prompt.set_cursor(#smelt.prompt.text())
  end
end

return M
