-- The autocomplete plugin owns this session-local index. A reference can
-- promote a workspace match but never creates an @ attachment on its own.
local Index = {}
Index.__index = Index
local MAX_BYTES = 200

function Index.new()
  return setmetatable({ entries = {}, mentioned = {} }, Index)
end

local function add(self, text, kind)
  local entries, mentioned = self.entries, self.mentioned
  if not text or #text < 4 or #text > MAX_BYTES then return end
  if not mentioned[text] then
    entries[#entries + 1] = text
    mentioned[text] = {}
  end
  mentioned[text][kind] = true
end

local function default_include(ref)
  if ref.host then return not ref.has_query and not ref.has_fragment end
  return ref.path or ref.source == "assistant" or (ref.kind == "name" and ref.source == "tool_summary")
end

function Index:update(rows, include)
  self.entries, self.mentioned, self.last = {}, {}, nil
  include = include or default_include
  for _, ref in ipairs(rows) do
    if include(ref) then
      add(self, ref.path or ref.text, ref.kind)
      if ref.path then add(self, ref.path:match("([^/]+%.[%w]+)$"), "name") end
      if ref.host then add(self, ref.host, "name") end
    end
  end
end

-- Require evidence in the typed prefix, not just in the candidate. In
-- particular, a bare word must not turn into a path or email address.
local function matches(self, text)
  local entries, mentioned, last = self.entries, self.mentioned, self.last
  if not entries[1] then return end
  -- Only inspect a token-sized tail, even after pasting a large prompt.
  local quote, prefix = text:match("(`?)([%w_./~:@+%-\128-\255]+)$", -MAX_BYTES - 2)
  if not prefix or #prefix > MAX_BYTES or utf8.len(prefix) < 3 or prefix:sub(1, 1) == "@" then return end
  -- Detection, preview and Tab all ask about the same token. The result is
  -- valid until the token or the set of replies changes.
  if last and last.prefix == prefix and last.quote == quote then return last end
  local code = quote == "`" or prefix:find("[_-]") or prefix:find("%l%u")
  if not code and not prefix:find("[/.@]") then return end
  local eligible = {
    code = code,
    path = prefix:find("/", 1, true),
    name = prefix:find(".", 1, true),
    email = prefix:find("@", 1, true),
    url = #prefix >= 10 and prefix:find("://", 1, true),
  }
  local items = {}
  for _, value in ipairs(entries) do
    if value:find(prefix, 1, true) == 1 then
      for kind in pairs(mentioned[value]) do
        if eligible[kind] then
          items[#items + 1] = { label = value, description = "Recent reference" }
          break
        end
      end
    end
  end
  self.last = { prefix = prefix, quote = quote, items = items }
  return self.last
end

function Index:suffix(text)
  local result = matches(self, text)
  if result and #result.items == 1 then return result.items[1].label:sub(#result.prefix + 1) end
end

function Index:choices(text)
  local result = matches(self, text)
  if result and #result.items > 1 then return result end
end

-- Promote only results that the workspace search itself returned. Preserve
-- its ordering within both groups, including matches from other projects.
function Index:rank_files(items, query)
  if not self.entries[1] or #query < 3 then return end
  local function is_path(value)
    return self.mentioned[value] and self.mentioned[value].path
  end
  local rest = {}
  local n = 0
  for _, item in ipairs(items) do
    local path = item.path or item.label
    local preferred = is_path(path) or is_path("./" .. path) or is_path(item.insert_text)
      or (item.root and is_path(item.root .. "/" .. path))
    if preferred then
      n = n + 1
      items[n] = item
    else
      rest[#rest + 1] = item
    end
  end
  if n > 0 then table.move(rest, 1, #rest, n + 1, items) end
end

return Index
