-- Pick a directory from the prompt. Typing fuzzy-finds directories below
-- `smelt.settings.directory_roots`; a query that starts with `/`, `~` or `..`
-- lists that directory instead, so any path stays reachable. Tab steps into a
-- row.

local file_row = require("smelt.widgets.file_row")
local search = require("smelt.widgets.search")
local spans = require("smelt.widgets.spans")

local function row(path)
  return { path = path, label = (spans.path(path):gsub("/*$", "/")), kind = "dir" }
end

-- The directory a path query names and the part typed after it, or nil for
-- a fuzzy query.
local function split(query)
  if not (query:match("^[/~]") or query:match("^%.%.?/") or query == "..") then return nil end
  if query == "~" or query == ".." or query:match("/%.%.$") then query = query .. "/" end
  return query:match("^(.*/)([^/]*)$")
end

local function browse(dir, name, limit)
  local root = smelt.path.resolve(dir)
  local result, err = __smelt_internal.fs.__complete_path(root, name:sub(1, 1) == "." and "." or "", { limit = limit })
  if not result then return nil, err end
  local rows, names = {}, {}
  for _, item in ipairs(result.items) do
    if item.kind == "dir" then
      rows[#rows + 1] = row(item.path)
      names[#names + 1] = item.label
    end
  end
  if name == "" then
    table.insert(rows, 1, row(root))
    return rows
  end
  local ranked = {}
  for i, index in ipairs(smelt.fuzzy.rank(names, name)) do ranked[i] = rows[index] end
  return ranked
end

-- Directories matching `query` below every root, best first, whether more may
-- come, and why a root could not be read.
local function find(source, query, limit)
  local found, seen, loading, problem = {}, {}, false, nil
  for _, root in ipairs(smelt.settings.directory_roots) do
    local cwd = smelt.path.resolve(smelt.path.expand(root))
    local result = smelt.files.search(query, { cwd = cwd, source = source, limit = limit })
    local pending = result.scanning or result.searching
    loading = loading or pending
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
  local rows = {}
  for i = 1, math.min(#found, limit) do rows[i] = row(found[i].path) end
  return rows, loading, problem
end

-- Yield for a directory and return its absolute path, or nil when dismissed.
-- `spec.source` is the `smelt.files.search` source to find directories in,
-- `spec.exclude` a set of paths to leave out, and `spec.name` the picker's
-- `smelt.ui` target.
return function(spec)
  local function provider(query, limit)
    local dir, name = split(query)
    local rows, loading, problem
    if dir then
      rows, problem = browse(dir, name, limit)
    else
      rows, loading, problem = find(spec.source, query, limit)
    end
    local items = {}
    for _, item in ipairs(rows or {}) do
      if not spec.exclude[item.path] then items[#items + 1] = item end
    end
    return {
      items = items, _highlight = { label = search.path(name or query) }, searching = loading or false,
      message = loading and "finding directories…" or problem or "no match; type a path such as ~/ or ../",
    }
  end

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
