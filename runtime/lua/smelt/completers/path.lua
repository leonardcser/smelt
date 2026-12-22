-- Tab completes a path within its directory, with optional extra candidates.

if not (smelt.prompt and smelt.prompt.register_completer and smelt.fs and smelt.path) then return end

local paths = require("smelt.completers.paths")
local file_row = require("smelt.widgets.file_row")
local search = require("smelt.widgets.search")

local function looks_like_path(token)
  return token:find("/", 1, true) and not token:find("://", 1, true)
end

local function list_dir_path(dir_token)
  if dir_token:sub(1, 1) == "~" then
    local ok, expanded = pcall(smelt.path.expand, dir_token)
    if ok then return expanded end
  end
  return dir_token
end

local function complete_path(token, limit)
  if not looks_like_path(token) then return { items = {} } end
  local dir, prefix = token:match("^(.*/)([^/]*)$")
  local result, err = __smelt_internal.fs.__complete_path(list_dir_path(dir), prefix, {
    limit = limit,
    insert_prefix = dir,
  })
  if not result then return { items = {}, status = "empty", message = err or "no matches" } end
  result._highlight = { label = search.path(prefix) }
  return result
end

smelt.prompt.register_completer({
  _input = __smelt_internal.prompt.__token,
  name = "path",
  item_key = paths.item_path,
  manual = true,
  auto = false,
  accept_single = true,
  limit = 200,
  detect = function(token, cpos)
    if looks_like_path(token:sub(1, cpos)) then return 0 end
  end,
  matches = function(anchor, text, cpos, limit)
    return complete_path(text:sub(anchor + 1, cpos), limit)
  end,
  render = file_row.row,
  query = function(text, anchor, cpos)
    return text:sub(anchor + 1, cpos)
  end,
  accept = function(item, anchor, _)
    if item._synthetic then return end
    local cpos = smelt.prompt.cursor()
    local insert = paths.item_path(item)
    if item.kind == "file" then insert = paths.quote_path_token(insert) .. " " end
    smelt.prompt.replace_range(anchor, cpos, insert)
  end,
})
