-- Prompt-docked pickers opened by `smelt.picker.new(spec)`.
-- Up/Down navigate, Tab inserts the label, Esc/Ctrl-C dismiss.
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
--   entry = { label, description?, prefix_style?, search_terms? }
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

local picker_rows = require("smelt.widgets.picker_rows")
local provider_rows = require("smelt.widgets.provider_rows")

local function synthetic(item)
  return type(item) == "table" and item._synthetic
end

local function resolve_items(items)
  return type(items) == "function" and items() or items
end

-- Open a prompt-docked picker into `picker` (see `widgets/picker.lua`).
-- Errors point at the caller of `smelt.picker.new`.
function __smelt_internal.picker.open_prompt(picker, spec)
  local on_select = spec.on_select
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
  local provider_state = nil

  local function read_provider(show_message)
    local normalized = provider_rows.normalize(provider_fn(query, limit), {
      show_message = show_message,
      loading_message = spec.loading_message or "searching…",
    })
    return normalized.rows, normalized
  end

  local function show(original, initial_provider_state)
    provider_state = initial_provider_state
    local keys = not provider_fn and not rank and search_keys(original) or nil
    local current, indices = original, nil
    if not provider_fn then current, indices = filter_items(original, query, rank, keys) end
    local selected = math.max(1, math.min(#current, math.floor(tonumber(spec.selected) or 1)))

    local function original_index()
      return indices and indices[selected] or selected
    end
    local handle = __smelt_internal.picker.open({
      items     = picker_rows(current, spec),
      placement = "prompt_docked",
    })
    picker._handle = handle
    handle:set_selected(selected)

    -- Claim modal ownership of the prompt so auto-completers (slash / @file /
    -- arg) stay quiet while this picker uses the prompt as its filter input.
    picker:_add(smelt.prompt.acquire and smelt.prompt.acquire() or nil)

    local function fire_on_select()
      local item = current[selected]
      if item and not synthetic(item) then picker:_call("on_select", on_select, item) end
    end
    fire_on_select()

    local function move(delta)
      local n = #current
      if n == 0 then return end
      selected = ((selected - 1 + delta) % n) + 1
      handle:set_selected(selected)
      fire_on_select()
    end

    local provider_poll_reg = nil
    local ensure_provider_poll

    local function stop_provider_poll()
      picker:_remove(provider_poll_reg)
      provider_poll_reg = nil
    end

    local function apply_provider_result(rows, normalized, reset_to_top)
      if provider_rows.should_keep_stale_rows(normalized, rows, current) then
        provider_state = normalized
        ensure_provider_poll()
        return
      end

      local old_key = (not reset_to_top) and provider_rows.item_key(current[selected]) or nil
      original = rows or {}
      current, indices = original, nil
      provider_state = normalized

      if #current == 0 then
        selected = 1
      else
        local fallback = reset_to_top and 1 or math.min(selected, #current)
        selected = provider_rows.select_row(current, old_key, not reset_to_top, fallback)
      end

      handle:set_items(picker_rows(current, spec), selected)
      fire_on_select()

      if normalized.loading then
        ensure_provider_poll()
      else
        stop_provider_poll()
      end
    end

    ensure_provider_poll = function()
      if not (provider_fn and smelt.timer and provider_state and provider_state.loading) then return end
      if provider_poll_reg then return end
      provider_poll_reg = smelt.timer.every(spec.poll_ms or 150, function()
        if not (provider_state and provider_state.loading) then
          stop_provider_poll()
          return
        end
        query = smelt.prompt.text() or ""
        local rows, normalized = read_provider(true)
        apply_provider_result(rows, normalized, false)
      end)
      picker:_add(provider_poll_reg)
    end

    local function apply_provider_rows(show_message, reset_to_top)
      local rows, normalized = read_provider(show_message)
      apply_provider_result(rows, normalized, reset_to_top)
    end

    ensure_provider_poll()

    -- Persistent mode only: refresh items in place after an on_enter callback.
    -- Anchors the cursor to the original item the user was on so reorders
    -- (filter ranking, list shuffles) don't strand the cursor on a different
    -- row. If the item dropped out of the filtered view, falls back to the
    -- nearest still-present position.
    local function refresh()
      if provider_fn then
        apply_provider_rows(true, false)
        return
      end

      local old_key = provider_rows.item_key(current[selected])
      original = resolve_items(spec.items) or {}
      keys = not rank and search_keys(original) or nil
      query = smelt.prompt.text() or ""
      current, indices = filter_items(original, query, rank, keys)
      selected = provider_rows.select_row(current, old_key, true, math.max(1, math.min(selected, #current)))
      handle:set_items(picker_rows(current, spec), selected)
      fire_on_select()
    end

    local function accept(action, item, index)
      picker:_finish(item and { action = action, index = index, item = item } or nil)
    end

    -- Picker renders reversed: index 1 is at the bottom (closest to prompt).
    -- Up moves toward worse matches; Down toward better (closer to prompt).
    picker:_add(prompt:key("up",    function() move(1)  end))
    picker:_add(prompt:key("down",  function() move(-1) end))
    picker:_add(prompt:key("c-k",   function() move(1)  end))
    picker:_add(prompt:key("c-j",   function() move(-1) end))
    picker:_add(prompt:key("c-p",   function() move(1)  end))
    picker:_add(prompt:key("c-n",   function() move(-1) end))
    picker:_add(prompt:key("enter", function()
      if persistent then
        local picked = current[selected]
        if not picked or synthetic(picked) then return end
        if not picker:_call("on_enter", on_enter, picked, original_index()) then
          picker:_finish(nil)
          return
        end
        refresh()
      else
        local item, index = current[selected], original_index()
        if synthetic(item) then return end
        if item then smelt.prompt.set_text("") end
        accept("enter", item, index)
      end
    end))
    picker:_add(prompt:key("tab", function()
      local item, index = current[selected], original_index()
      if synthetic(item) then return end
      if item then smelt.prompt.set_text(type(item) == "string" and item or item.label) end
      accept("tab", item, index)
    end))
    picker:_add(prompt:key("esc", function() picker:_dismiss() end))
    picker:_add(prompt:key("c-c", function() picker:_dismiss() end))

    picker:_add(prompt:on("text_changed", function(ctx)
      query = ctx.text or ""
      if provider_fn then
        apply_provider_rows(false, true)
        return
      end

      current, indices = filter_items(original, query, rank, keys)
      -- Reset selection to the top match on each keystroke; the user is
      -- searching, so "best match" beats "stay where you were".
      selected = 1
      handle:set_items(picker_rows(current, spec), 1)
      fire_on_select()
    end))
  end

  if not provider_fn then
    local original = resolve_items(spec.items)
    if type(original) ~= "table" or #original == 0 then error(empty_error, 3) end
    show(original, nil)
    return
  end

  local rows, normalized = read_provider(false)
  if #rows > 0 or not normalized.loading then
    if #rows == 0 then error(empty_error, 3) end
    show(rows, normalized)
    return
  end

  -- Wait quietly for the provider's first rows, then show a loading row
  -- after `loading_delay_ms`. Closing the picker meanwhile ends the wait.
  smelt.spawn(function()
    local tick_ms = spec.loading_poll_ms or 50
    local delay_ms = spec.loading_delay_ms or 150
    local elapsed = 0
    repeat
      smelt.sleep(tick_ms)
      if picker._finished then return end
      elapsed = elapsed + tick_ms
      rows, normalized = read_provider(elapsed >= delay_ms)
    until #rows > 0 or not normalized.loading
    if #rows == 0 then
      picker:_finish(nil)
      error(empty_error, 0)
    end
    show(rows, normalized)
  end)
end
