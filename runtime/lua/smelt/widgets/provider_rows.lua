-- Row helpers for local candidates and async providers used by completers and prompt
-- pickers. A provider returns a `smelt.picker.Page` or a plain row list. Loading messages are caller-controlled so UIs can delay
-- them or keep stale rows.

local M = {}

local search = require("smelt.widgets.search")

-- A filter over a fixed candidate set returns a page per query (see
-- `smelt.widgets.search`): by name unless the caller supplies `rank`.
function M.filter(items, rank)
  return function(query)
    return smelt.perf.time("picker:rank", function()
      if not rank then return search.named(items, query) end
      local rows, indices = {}, {}
      for _, idx in ipairs(rank(items, query) or {}) do
        if type(idx) == "number" and items[idx] then
          rows[#rows + 1] = items[idx]
          indices[#indices + 1] = idx
        end
      end
      return { items = rows, indices = indices }
    end)
  end
end

-- True while a provider is still loading.
function M.is_loading(result)
  return type(result) == "table"
    and (result.scanning == true or result.searching == true)
    or false
end

-- Return display rows and the provider result, if any.
-- `opts.show_message` shows the result message while loading, and
-- `opts.loading_message` stands in for a loading result without one.
function M.normalize(result, opts)
  opts = opts or {}
  local is_provider = type(result) == "table" and result.items ~= nil
  local rows = is_provider and (result.items or {}) or (result or {})
  local loading = M.is_loading(result)
  local message = is_provider and (result.message or (loading and opts.loading_message))
  if is_provider and #rows == 0 and message and (opts.show_message or not loading) then
    rows = { { label = message, description = result.status, _synthetic = true } }
  end
  return rows, is_provider and result or nil
end

-- The stable identity key used to preserve selection across provider refreshes.
function M.item_key(item)
  if type(item) == "string" then return item end
  if not item then return nil end
  return item.id or item.path or item.insert_text or item.label or item
end

local function has_real_rows(rows)
  for _, row in ipairs(rows or {}) do
    if not row._synthetic then return true end
  end
  return false
end

local function synthetic_only(rows)
  local list = rows or {}
  return #list == 1 and list[1]._synthetic == true
end

-- Keep stale rows visible while a provider is loading an empty or synthetic
-- refresh, instead of flashing to a status row.
function M.should_keep_stale_rows(result, rows, current_rows)
  local list = rows or {}
  return M.is_loading(result)
    and (#list == 0 or synthetic_only(list))
    and has_real_rows(current_rows)
end

-- Look for rows quietly before opening. The owner stops it when the query
-- changes, the picker closes, or the first rows arrive.
function M.wait(spec, tick)
  local interval, delay = spec.loading_poll_ms or 50, spec.loading_delay_ms or 150
  local elapsed = 0
  local answers = smelt.signal.on("search_answers", function() tick(elapsed >= delay) end)
  local timer = smelt.timer.every(interval, function()
    elapsed = elapsed + interval
    tick(elapsed >= delay)
  end)
  return smelt.reg.new(function()
    answers:remove()
    timer:remove()
  end)
end

local function position(rows, item, key)
  if not item or item._synthetic then return end
  local id = key(item)
  if id == nil then return end
  for i, row in ipairs(rows) do
    if not row._synthetic and key(row) == id then return i end
  end
end

-- Both prompt-docked pickers use the same navigation, selection and polling.
-- The caller owns the query and decides what accepting a row does.
function M.open(picker, spec, rows, result, refresh, selected)
  -- Keep the page highlight with its results, including while a new query
  -- is pending. Callbacks and acceptance always receive the original items.
  local options = setmetatable({ highlight = result and result.highlight }, { __index = spec })
  local list = picker:_open(rows, "prompt_docked", options)
  -- Release the prompt last, after polling stops and any draft is restored.
  picker:_add(smelt.prompt.acquire())
  local view = {}
  if selected then list:set_cursor(selected) end
  local timer
  local function poll(state)
    if not M.is_loading(state) then
      picker:_remove(timer)
      timer = nil
    elseif not timer then
      timer = picker:_add(smelt.timer.every(spec.poll_ms or 150, refresh))
    end
  end
  poll(result)
  if spec.matches or spec.provider then picker:_add(smelt.signal.on("search_answers", refresh)) end

  -- `query` produced the visible rows and `wanted` is the latest one. While
  -- they differ the rows are stale, and an accept waits for the fresh ones.
  local choose
  function view:bind(query, accept)
    self.query, self.wanted = result and result.answers or query, query
    function choose(action)
      if self.wanted ~= self.query then
        self.queued = { action = action, query = self.wanted }
        return
      end
      local index = list:cursor()
      local item = rows[index]
      if item and item._synthetic then return end
      accept(action, item, index)
    end
    picker:_bind(function(delta)
      local n = #rows
      if n == 0 then return end
      list:set_cursor(((list:cursor() - 1 + delta) % n) + 1)
      picker:_select()
    end, function() choose("enter") end, function() choose("tab") end)
    picker:_select()
  end

  -- The accept waiting for the rows of `query`: "enter", "tab" or nil.
  function view:waiting(query)
    local queued = self.queued
    return queued and queued.query == query and queued.action or nil
  end

  function view:update(next_rows, state, query, keep_position)
    poll(state)
    self.wanted = query
    if M.should_keep_stale_rows(state, next_rows, rows) then return end
    -- Compare against the query that produced the visible rows, even after a stale refresh.
    local answered = state and state.answers or query
    local index = 1
    if answered == self.query then
      local cursor = list:cursor()
      index = position(next_rows, rows[cursor], spec.item_key or M.item_key) or (keep_position and cursor) or 1
    end
    rows, self.query = next_rows, answered
    options.highlight = state and state.highlight
    picker:_set_items(rows, index)
    local action = self:waiting(query)
    self.queued = nil
    if action then choose(action) end
  end
  return view
end

return M
