-- Standalone inline completer specs. Requiring this module registers nothing.
local M = {}

local function next_word(text, suffix)
  local word = suffix:match("^(%s*%S+)%s")
  if word then return { text = text .. word } end
end

local function append(text, suffix)
  return { text = text .. suffix, partial = next_word(text, suffix), _rebase_partial = next_word }
end

local function eligible(text, cursor)
  return cursor == #text and text ~= "" and not text:find("^%s*[/!:]")
end

--- Adapt a synchronous or yieldable suffix predictor to an inline suggestion.
---@param complete fun(text: string): smelt.text.Prediction?
---@param opts? { min_confidence?: number }
function M.predict(complete, opts)
  assert(type(complete) == "function", "expected a prediction function")
  local min = opts and opts.min_confidence
  if min == nil then min = 0.68 end
  assert(type(min) == "number" and min >= 0 and min <= 1, "min_confidence must be from 0 to 1")
  return { inline = function(text, cursor)
    if not eligible(text, cursor) then return end
    local hit = complete(text)
    if hit and hit.confidence >= min and utf8.len(hit.suffix) >= 2 then
      return append(text, hit.suffix)
    end
  end }
end

---@param model smelt.text.WordModel
---@param opts? { min_confidence?: number }
function M.model(model, opts)
  return M.predict(function(text) return model:complete(text) end, opts)
end

---@param opts? { min_confidence?: number }
function M.history(opts)
  return M.predict(function(text) return smelt.history.complete(text) end, opts)
end

-- Sort once. A prefix is unambiguous if only the lower bound matches.
local function dictionary(entries, whole_prompt)
  local keys, spelling, longest = {}, {}, 0
  for _, entry in ipairs(entries) do
    assert(type(entry) == "string" and entry ~= "", "expected a nonempty completion")
    local key = entry:lower()
    if not spelling[key] then
      keys[#keys + 1] = key
      spelling[key] = entry
      longest = math.max(longest, #entry)
    end
  end
  table.sort(keys)
  return { inline = function(text, cursor)
    if not eligible(text, cursor) then return end
    local prefix = whole_prompt and text or text:match("([%w_+%.%-\128-\255]+)$", -longest - 1)
    if not prefix or #prefix >= longest then return end
    local key = prefix:lower()
    local lo, hi = 1, #keys + 1
    while lo < hi do
      local mid = (lo + hi) // 2
      if keys[mid] < key then lo = mid + 1 else hi = mid end
    end
    local first, second = keys[lo], keys[lo + 1]
    if not first or first == key or first:sub(1, #key) ~= key then return end
    if second and second:sub(1, #key) == key then return end
    local entry = spelling[first]
    return append(text:sub(1, #text - #prefix) .. entry:sub(1, #prefix), entry:sub(#prefix + 1))
  end }
end

---@param entries string[]
function M.words(entries) return dictionary(entries, false) end

---@param entries string[]
function M.phrases(entries) return dictionary(entries, true) end

function M.references(opts)
  local index = require("smelt.prompt_references").new()
  opts = opts or {}
  local query = {
    sources = opts.sources or { "assistant", "tool_summary", "tool_argument", "tool_output", "exec" },
    per_source = opts.per_source or 3,
    kinds = opts.kinds,
    limit = opts.limit,
  }
  local include = opts.include
  assert(include == nil or type(include) == "function", "include must be a function")
  return {
    inline = function(text, cursor)
      if not eligible(text, cursor) then return end
      local suffix = index:suffix(text)
      if suffix and utf8.len(suffix) >= 2 then return append(text, suffix) end
    end,
    attach = function(invalidate)
      index:update({})
      local task, latest
      local function cancel()
        latest = nil
        if task then task:remove() end
      end
      local function refresh()
        if latest and not latest:alive() then
          index:update({})
          invalidate()
        end
        cancel()
        local guard = smelt.guard({ "session", "history" })
        latest = guard
        task = smelt.spawn(function()
          if latest ~= guard or not guard:alive() then return end
          local rows = smelt.transcript.references(query)
          if latest == guard and guard:alive() then
            index:update(rows or {}, include)
            invalidate()
          end
        end)
      end
      refresh()
      return smelt.reg.compose(
        smelt.reg.new(cancel),
        smelt.events.on({ "ready", "block_done", "turn_end" }, refresh),
        smelt.signal.on({ "session_epoch", "history_epoch" }, refresh),
        smelt.prompt.register_completer({ extend = "path", candidates = function(before) return index:choices(before) end }),
        smelt.prompt.register_completer({ extend = "file", rank = function(items, search) index:rank_files(items, search) end })
      )
    end,
  }
end

return M
