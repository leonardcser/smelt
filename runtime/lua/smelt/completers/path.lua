-- Plain path completer - Tab completes the filesystem path token under the
-- cursor. It is manual-only and directory-scoped, matching shell completion
-- rather than workspace fuzzy search.

if not (smelt.prompt and smelt.prompt.register_completer and smelt.fs and smelt.path) then return end

local path_format = require("smelt.completers.path_format")
local file_row = require("smelt.widgets.file_row")

local function looks_like_path(token)
  if token:find("://", 1, true) then return false end
  return token:sub(1, 1) == "/"
      or token:sub(1, 2) == "~/"
      or token:sub(1, 2) == "./"
      or token:sub(1, 3) == "../"
      or token:find("/", 1, true) ~= nil
end

local function split_token(token)
  local slash = token:match("^.*()/")
  if slash then
    return token:sub(1, slash), token:sub(slash + 1)
  end
  return "", token
end

local function list_dir_path(dir_token)
  if dir_token == "" then return "." end
  if dir_token:sub(1, 1) == "~" then
    local ok, expanded = pcall(smelt.path.expand, dir_token)
    if ok then return expanded end
  end
  return dir_token
end

local function query_at(anchor, text, cpos)
  local token = text:sub(anchor + 1, cpos)
  local dir_token, prefix = split_token(token)
  return {
    dir_token = dir_token,
    dir_path = list_dir_path(dir_token),
    prefix = prefix,
  }
end

local function complete_path(token, limit)
  local result, err = __smelt_internal.fs.__complete_path(token.dir_path, token.prefix, {
    limit = limit,
    insert_prefix = token.dir_token,
  })
  if result then return result end
  return { items = {}, status = "empty", message = err or "no matches" }
end

smelt.prompt.register_completer({
  _input = __smelt_internal.prompt.__token,
  manual = true,
  auto = false,
  accept_single = true,
  limit = 200,
  render = function(item) return file_row.picker(item) end,
  detect = function(token, cpos)
    if looks_like_path(token:sub(1, cpos)) then return 0 end
  end,
  matches = function(anchor, text, cpos, limit)
    return complete_path(query_at(anchor, text, cpos), limit)
  end,
  query = function(text, anchor, cpos)
    return text:sub(anchor + 1, cpos)
  end,
  accept = function(item, anchor, _)
    if item._synthetic then return end
    local cpos = smelt.prompt.cursor()
    local insert = path_format.item_path(item)
    if item.kind == "file" then insert = path_format.quote_path_token(insert) .. " " end
    smelt.prompt.replace_range(anchor, cpos, insert)
  end,
})
