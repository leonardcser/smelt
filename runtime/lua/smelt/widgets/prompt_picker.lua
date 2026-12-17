-- Prompt-docked pickers opened by `smelt.picker.new(spec)`.
-- Up/Down navigate, Tab inserts the label, Esc/Ctrl-C or a click outside
-- dismiss. Typing filters, so a picker that closes without a choice puts the
-- prompt back as it was. Enter with no match does nothing.
--
-- Two modes, distinguished by whether `on_enter` is supplied:
--
--   Single-shot (no on_enter):
--     Enter accepts and closes. `wait()` returns `{ index, item, action }` on
--     accept (action: "enter" | "tab"), or `nil` on dismiss.
--
--   Persistent (on_enter is a function):
--     Enter fires `on_enter(item, index)` and the picker stays open.
--     `spec.items` may be a function - it's re-evaluated after each
--     on_enter so callbacks that mutate state (toggle settings, etc.)
--     see the refreshed list without rebuilding the picker. The cursor
--     stays on the same row. `wait()` returns nil when the user dismisses.
--
-- spec.items     = { entry, ... } | function() -> { entry, ... }
--   entry = { label, description?, current?, prefix_style?, search_terms? }
-- spec.on_select = function(item)   -- fires on navigation
-- spec.on_enter  = function(item, index)  -- persistent mode; see above
-- spec.rank      = function(items, query) -> { index, ... }
--   Returns 1-based indices into `items` in display order; missing/invalid
--   indices are ignored.
-- spec.provider  = function(query, limit) -> { items, searching?, scanning?, message?, status? }
--   Provider results use the same contract as completers. While loading, the
--   picker keeps stale rows and polls until fresh rows arrive. Until the
--   first rows arrive the picker is not shown.

local function search_keys(items)
  local keys = {}
  for i, item in ipairs(items) do
    keys[i] = type(item) == "string" and item
      or item._hay or ((item.label or "") .. " " .. (item.description or "") .. " " .. (item.search_terms or ""))
  end
  return keys
end

local function filter_items(items, query, rank, keys)
  if query == "" and not rank then return items, nil end
  local order = smelt.perf.time("picker:rank", function()
    if rank then return rank(items, query) or {} end
    return smelt.fuzzy.rank(keys, query)
  end)
  local rows, indices = {}, {}
  for _, idx in ipairs(order) do
    if type(idx) == "number" and items[idx] then
      rows[#rows + 1] = items[idx]
      indices[#indices + 1] = idx
    end
  end
  return rows, indices
end

local provider_rows = require("smelt.widgets.provider_rows")

local function resolve_items(items)
  return type(items) == "function" and items() or items
end

-- Open a prompt-docked picker into `picker` (see `widgets/picker.lua`).
-- Errors point at the caller of `smelt.picker.new`.
function __smelt_internal.picker.open_prompt(picker, spec)
  local on_enter = spec.on_enter
  local rank = spec.rank
  if rank ~= nil and type(rank) ~= "function" then
    error("smelt.picker.new: spec.rank must be a function", 3)
  end
  local provider_fn = spec.provider
  if provider_fn ~= nil and type(provider_fn) ~= "function" then
    error("smelt.picker.new: spec.provider must be a function", 3)
  end
  if provider_fn == nil and spec.items == nil then
    error("smelt.picker.new: spec.items or spec.provider required", 3)
  end
  local persistent = type(on_enter) == "function"
  local empty_error = "smelt.picker.new: spec.items or spec.provider must resolve to a non-empty table"

  local prompt = smelt.prompt.win
  local query = smelt.prompt.text() or ""
  local limit = spec.limit or 200

  local function read_provider(show_message)
    return provider_rows.normalize(provider_fn(query, limit), {
      show_message = show_message,
      loading_message = spec.loading_message or "searching…",
    })
  end

  local function show(original, initial_provider_state)
    local keys = not provider_fn and not rank and search_keys(original) or nil
    local rows, indices = original, nil
    if not provider_fn then rows, indices = filter_items(original, query, rank, keys) end
    local selected = math.max(1, math.min(#rows, math.floor(tonumber(spec.selected) or 1)))
    local view
    local function update(refresh)
      local text = smelt.prompt.text() or ""
      if not refresh and text == query then return end
      query = text
      local next_rows, result
      if provider_fn then
        next_rows, result = read_provider(refresh)
      else
        if refresh then
          original = resolve_items(spec.items) or {}
          keys = not rank and search_keys(original) or nil
        end
        next_rows, indices = filter_items(original, query, rank, keys)
      end
      view:update(next_rows, result, query, view.selected)
    end
    local function refresh() update(true) end
    view = provider_rows.open(picker, spec, rows, initial_provider_state, refresh, selected)

    -- Claim modal ownership of the prompt so auto-completers (slash / @file /
    -- arg) stay quiet while this picker uses the prompt as its filter input.
    picker:_add(smelt.prompt.acquire and smelt.prompt.acquire() or nil)

    local restore = __smelt_internal.prompt.__save_draft()
    local session = smelt.guard("session")
    picker:_add(smelt.reg.new(function()
      if not picker._result and session:alive() then restore() end
    end))

    view:bind(query, function(action, item, index)
      if not item then return end
      if indices then index = indices[index] end
      if persistent and action == "enter" then
        if not picker:_call("on_enter", on_enter, item, index) then return picker:_finish(nil) end
        if not picker._finished then refresh() end
        return
      end
      local label = type(item) == "string" and item or item.label
      smelt.prompt.set_text(action == "enter" and "" or label)
      picker:_finish({ action = action, index = index, item = item })
    end)

    picker._sync = function() update(false) end
    picker:_add(prompt:on("text_changed", picker._sync))
  end

  if not provider_fn then
    local original = resolve_items(spec.items)
    if type(original) ~= "table" or #original == 0 then error(empty_error, 3) end
    show(original, nil)
    return
  end

  local rows, result = read_provider(false)
  if #rows > 0 or not provider_rows.is_loading(result) then
    if #rows == 0 then error(empty_error, 3) end
    show(rows, result)
    return
  end

  local pending
  pending = picker:_add(provider_rows.wait(spec, function(show_message)
    query = smelt.prompt.text() or ""
    rows, result = read_provider(show_message)
    if #rows == 0 and provider_rows.is_loading(result) then return end
    picker:_remove(pending)
    if #rows == 0 then
      picker:_finish(nil)
      error(empty_error, 0)
    end
    show(rows, result)
  end))
end
