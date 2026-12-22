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
--   Typing ranks entries by label, then by text in their description or
--   search terms, and highlights what matched.
-- spec.on_select = function(item)   -- fires on navigation
-- spec.on_enter  = function(item, index)  -- persistent mode; see above
-- spec.rank      = function(items, query) -> { index, ... }
--   Replaces the default ranking, without highlights. Returns 1-based
--   indices into `items` in display order; missing/invalid indices are ignored.
-- spec.provider  = function(query, limit) -> { items, searching?, scanning?, message?, status? }
--   Provider results use the same contract as completers. While loading, the
--   picker keeps stale rows and polls until fresh rows arrive. Until the
--   first rows arrive the picker is not shown.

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

  local function show(rows, page)
    local filter
    if not provider_fn then
      filter = provider_rows.filter(rows, rank)
      page = filter(query)
      rows = page.items
    end
    local selected = math.max(1, math.min(#rows, math.floor(tonumber(spec.selected) or 1)))
    local view
    local function update(refresh)
      local text = smelt.prompt.text() or ""
      if not refresh and text == query then return end
      query = text
      local next_rows
      if provider_fn then
        next_rows, page = read_provider(refresh)
      else
        if refresh then filter = provider_rows.filter(resolve_items(spec.items) or {}, rank) end
        page = filter(query)
        next_rows = page.items
      end
      view:update(next_rows, page, query, true)
    end
    local function refresh() update(true) end
    view = provider_rows.open(picker, spec, rows, page, refresh, selected)

    local restore = smelt.prompt.save_draft()
    picker:_add(smelt.reg.new(function()
      if not picker._result then restore() end
    end))

    view:bind(query, function(action, item, index)
      if not item then return end
      if page and page.indices then index = page.indices[index] end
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
