-- Row helpers for async search providers used by completers and prompt
-- pickers. A provider returns `{ items, searching?, scanning?, message?, status? }`
-- or a plain row list. Loading messages are caller-controlled so UIs can delay
-- them or keep stale rows.

local picker_rows = require("smelt.widgets.picker_rows")
local M = {}

-- True while a provider is still loading.
function M.is_loading(result)
  return type(result) == "table"
    and (result.scanning == true or result.searching == true or result.loading == true)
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

-- Poll quietly before opening. The owner stops the timer when the query
-- changes, the picker closes, or the first rows arrive.
function M.wait(spec, tick)
  local interval, delay = spec.loading_poll_ms or 50, spec.loading_delay_ms or 150
  local elapsed = 0
  return smelt.timer.every(interval, function()
    elapsed = elapsed + interval
    tick(elapsed >= delay)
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
  local handle = picker:_open(picker_rows(rows, spec), "prompt_docked")
  local view = { selected = selected or 1 }
  if selected then handle:set_selected(selected) end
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

  local function select()
    local item = rows[view.selected]
    picker:_select(item and not item._synthetic and item or nil)
  end

  function view:bind(query, accept)
    self.query = query
    local function choose(action)
      local item = rows[self.selected]
      if item and item._synthetic then return end
      accept(action, item, self.selected)
    end
    picker:_bind(-1, function(delta)
      local n = #rows
      if n == 0 then return end
      self.selected = ((self.selected - 1 + delta) % n) + 1
      handle:set_selected(self.selected)
      select()
    end, function() choose("enter") end, function() choose("tab") end)
    select()
  end

  function view:update(next_rows, state, query, fallback)
    poll(state)
    if M.should_keep_stale_rows(state, next_rows, rows) then return end
    -- Compare against the query that produced the visible rows, even after a stale refresh.
    local index = 1
    if query == self.query then
      index = position(next_rows, rows[self.selected], spec.item_key or M.item_key) or fallback or 1
    end
    self.selected = math.max(1, math.min(index, #next_rows))
    rows, self.query = next_rows, query
    handle:set_items(picker_rows(rows, spec), self.selected)
    select()
  end
  return view
end

return M
