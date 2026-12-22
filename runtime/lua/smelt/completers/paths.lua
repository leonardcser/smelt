local M = {}
local search = require("smelt.widgets.search")

function M.workspace(query, limit, kind)
  local page = smelt.files.search(query, {
    limit = limit, include_dirs = kind ~= "file", source = kind == "dir" and "directories" or "workspace",
  })
  page._highlight = { label = search.path(query) }
  return page
end

-- Explicit roots switch from indexed search to browsing one directory.
function M.split(query)
  if not (query:match("^[/~]") or query:match("^%.%.?/") or query == "..") then return nil end
  if query == "~" or query == ".." or query:match("/%.%.$") then query = query .. "/" end
  return query:match("^(.*/)([^/]*)$")
end

-- With nothing typed after it, `dir` itself comes first where it is an answer.
function M.browse(dir, name, limit, kind)
  local path = smelt.path.resolve(dir)
  local rows, err = __smelt_internal.fs.__complete_path(path, name, {
    limit = limit, insert_prefix = dir, kind = kind,
  })
  if not rows then return nil, err end
  if name == "" and kind ~= "file" then
    table.insert(rows.items, 1, { label = dir, path = path, insert_text = dir, kind = "dir" })
  end
  return rows.items
end

function M.item_path(item)
  return item.insert_text or item.path or item.label or ""
end

function M.matches(query, limit, kind)
  local dir, name = M.split(query)
  if not dir then return M.workspace(query, limit, kind) end
  return { items = M.browse(dir, name, limit, kind) or {}, _highlight = { label = search.path(name) } }
end

function M.quote_at(text)
  if text:find(" ", 1, true) then
    return '@"' .. text .. '"'
  end
  return "@" .. text
end

function M.quote_path_token(text)
  if text:find([=[[%s"'\]]=]) then
    return '"' .. text:gsub('(["\\])', '\\%1') .. '"'
  end
  return text
end

return M
