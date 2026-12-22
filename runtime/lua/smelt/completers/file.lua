-- `@file` completer - opens when the cursor sits inside an `@…` zone (an `@`
-- followed by non-whitespace bytes, or just `@` itself). Selecting an entry
-- inserts `@path ` (or `@"quoted path" ` when the label contains a space).

if not (smelt.prompt and smelt.prompt.register_completer and smelt.files) then return end

local paths = require("smelt.completers.paths")
local file_row = require("smelt.widgets.file_row")
local search = require("smelt.widgets.search")

local function query_at(anchor, text, cpos)
  if cpos > anchor + 1 then return text:sub(anchor + 2, cpos) end
  return ""
end

smelt.prompt.register_completer({
  _input = __smelt_internal.prompt.__token,
  name = "file",
  limit = 200,
  loading_poll_ms = 16,
  poll_ms = 16,
  detect = function(token)
    -- The token includes the character under the cursor, so a cursor
    -- directly on the leading @ also opens completion.
    if token:sub(1, 1) == "@" and not token:find("@", 2, true) then return 0 end
  end,
  matches = function(anchor, text, cpos, limit)
    local query = query_at(anchor, text, cpos)
    local page = smelt.files.search(query, { limit = limit, include_dirs = true })
    page._highlight = { label = search.path(query) }
    return page
  end,
  render = file_row.row,
  query = function(text, anchor, cpos)
    return query_at(anchor, text, cpos)
  end,
  accept = function(item, anchor, _)
    if item._synthetic then return end
    -- Replace from `@` through the cursor with the quoted token + trailing space.
    local cpos = smelt.prompt.cursor()
    smelt.files.accept(item)
    smelt.prompt.replace_range(anchor, cpos, paths.quote_at(paths.item_path(item)) .. " ")
  end,
})
