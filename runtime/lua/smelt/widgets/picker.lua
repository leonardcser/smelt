-- Implements `smelt.picker.new(spec)`. Navigation, selection, and
-- Enter/Esc resolution live here and in `prompt_picker.lua`; Rust provides
-- the overlay window.
--
-- Selection is the buffer cursor, so wheel-scroll naturally pans the list
-- while the highlight tracks the cursor's screen row - same model as the
-- resume/rewind dialogs.

smelt.picker = {}
local internal = {}
__smelt_internal.picker = internal
local open_rows = require("smelt.widgets.picker_rows")
local ui = smelt.ui
local compose = ui.composer("picker", { root = { "list", "header" } })

smelt.keymap.scope("picker", {
  description = "Pickers", extends = "list.nav",
  actions = { submit = "Accept selection", dismiss = "Close picker" },
  keys = { { "", "<CR>", "submit" }, { "", "<Esc>", "dismiss" }, { "", "<C-c>", "dismiss" } },
})
smelt.keymap.scope("picker.prompt", {
  description = "Pickers filtering the prompt", extends = "picker",
  actions = { complete = "Complete the selection" },
  keys = { { "", "<Tab>", "complete" } },
})

--- Row accepted by pickers. A bare string is treated as `{ label = string }`.
---@class smelt.picker.Item
---@field label string Primary text shown for this row.
---@field description? string Secondary text shown next to the label.
---@field current? boolean Show a check after the label without moving the selection.
---@field prefix? string Small prefix rendered before the label.
---@field prefix_style? string|smelt.Style Shared style for the prefix: a theme group or style table.
---@field label_style? string|smelt.Style Shared style for the label: a theme group or style table.
---@field search_terms? string Extra words that find this row when typed. Never shown.

--- What a provider returns for one query. smelt asks again until neither
--- `searching` nor `scanning` is set, and keeps stale rows meanwhile.
---@class smelt.picker.Page
---@field items table[] Ranked rows.
---@field searching? boolean More rows may come for this query.
---@field scanning? boolean The candidates are still being collected.
---@field answers? string The earlier query that the rows match, while those of this query load.
---@field message? string Shown as the only row when there are none.
---@field status? string Dimmed beside `message`.
---@field highlight? smelt.picker.Highlight What the query matched.

--- Functions that find the matched text of a row, as sorted disjoint ranges:
--- zero-based start and exclusive end bytes on grapheme boundaries.
---@class smelt.picker.Highlight
---@field label? fun(text: string): integer[][] Matches in the label.
---@field description? fun(text: string): integer[][] Matches in the description, shown when the label has none.

--- Accepted value returned by `picker:wait()`; dismissal returns `nil`.
---@class smelt.picker.Result
---@field index integer 1-based accepted item index.
---@field item any Original item from `spec.items`.
---@field action "enter"|"tab" Accept action. Floating pickers return `"enter"`.

--- An open picker returned by `smelt.picker.new`.
---@class smelt.picker.Picker
---@field wait fun(self: smelt.picker.Picker): smelt.picker.Result? Yield until the user accepts or dismisses and return the choice (`nil` when dismissed or closed). Returns at once if the picker already finished. Call from inside `smelt.spawn(fn)` or a tool's `execute`; cancelling the waiting task closes the picker.
---@field close fun(self: smelt.picker.Picker) Close the picker; `wait()` returns `nil`. Does not call `on_dismiss`.
---@field selected fun(self: smelt.picker.Picker): any Current original item, or nil while loading, empty or closed.
---@field move fun(self: smelt.picker.Picker, delta: integer) Move in result order. Positive values move toward later matches.
---@field submit fun(self: smelt.picker.Picker) Accept like Enter, including persistent `on_enter` handling.
---@field win fun(self: smelt.picker.Picker): smelt.win.Win? Return the picker window, to restyle it with `win:configure`. `nil` while a provider's first rows load or after the picker finished. Do not rewrite its buffer: the list materializes rows as its view scrolls.

local Picker = {}
Picker.__index = Picker

function Picker:wait()
  if self._finished then return self._result end
  if not coroutine.isyieldable() then
    error("smelt.picker.Picker:wait: call from inside smelt.spawn(fn) or tool.execute", 2)
  end
  local ok, result = pcall(smelt.task.external, function(id)
    self._waiters[#self._waiters + 1] = id
  end, { interactive = true })
  if not ok then
    self:close()
    error(result, 0)
  end
  return result
end

function internal.controller(spec)
  return setmetatable({ _spec = spec, _regs = {}, _waiters = {}, _finished = false }, Picker)
end

function Picker:close()
  self:_finish(nil)
end

function Picker:win()
  if not self._finished and self._list then return self._list:win() end
end

-- Track a registration torn down when the picker finishes.
function Picker:_add(registration)
  if registration then self._regs[#self._regs + 1] = registration end
  return registration
end

function Picker:_remove(registration)
  if not registration then return end
  for i = #self._regs, 1, -1 do
    if self._regs[i] == registration then
      table.remove(self._regs, i)
      break
    end
  end
  registration:remove()
end

-- Run a spec callback, reporting errors. Returns whether it succeeded.
function Picker:_call(name, callback, ...)
  if type(callback) ~= "function" then return true end
  local ok, err = pcall(callback, ...)
  if not ok then smelt.notify.error("picker " .. name .. ": " .. tostring(err)) end
  return ok
end

function Picker:_finish(result, after_close)
  if self._finished then return false end
  self._finished = true
  self._result = result
  for i = #self._regs, 1, -1 do self._regs[i]:remove() end
  self._regs = {}
  self._move, self._submit, self._items, self._sync = nil, nil, nil, nil
  if self._overlay then
    self._overlay:close()
    self._overlay, self._list, self._rows = nil, nil, nil
  end
  self._selected = nil
  if after_close then after_close() end
  local waiters = self._waiters
  self._waiters = {}
  for _, id in ipairs(waiters) do smelt.task.resume(id, result) end
  return true
end

function Picker:_dismiss()
  return self:_finish(nil, function()
    self:_call("on_dismiss", self._spec.on_dismiss)
  end)
end

function Picker:_set_items(items, index)
  self._items, self._notified = items, nil
  self._list:set_items(self._rows(items))
  self._list:set_cursor(index)
  self:_select()
end

local function above_input(win)
  local rect, input = win:rect(), smelt.prompt.win:rect()
  return not rect or not input or rect.y < input.y
end

function Picker:_open(items, placement, spec)
  local on_select, selected = ui.selection()
  self._selected = selected
  local name = self._spec.name
  local docked = placement == "prompt_docked"
  local overlay = { anchor = "center", on_close = function() self:_dismiss() end }
  if docked then
    overlay.anchor, overlay.target, overlay.z = "popup", "prompt", 41
    overlay.fallback, overlay.input = smelt.prompt.win, smelt.prompt.win
  elseif placement == "bottom" then
    overlay.anchor = "dock_bottom"
  elseif placement == "cursor" then
    overlay.anchor, overlay.row_offset, overlay.width = "cursor", 1, "fit"
  end
  local function layout_rows(leaf)
    local parts = { list = leaf }
    if name then parts.header = ui.slot(name, { data = self, on_select = on_select }) end
    local layout = parts.header and ui.vbox({ { parts.header, height = "fit" }, { parts.list, height = "fit" } }) or parts.list
    return compose("root", {
      default = layout, parts = parts, required = { "list" },
      data = { name = name, picker = self, placement = placement or "center", on_select = on_select },
    })
  end
  local list, popup, format = open_rows(items, {
    rows = spec, overlay = overlay, layout = layout_rows,
    inert = docked, max_rows = docked and 8 or nil, reverse = docked and above_input or nil,
  })
  local win = list:win()
  win:on("dismiss", overlay.on_close)
  self._overlay, self._list, self._rows, self._items = popup, list, format, items
  if not docked then win:focus() end
  local window = smelt.ui.presentation(name).window
  if window then
    local ok, err = pcall(function() self:win():configure(window) end)
    if not ok then smelt.notify.error("picker window: " .. tostring(err)) end
  end
  return list
end

-- Key actions notify synchronously. Cursor events also cover mouse movement
-- and direct window edits, without replaying the same selection twice.
function Picker:_select()
  if self._finished then return end
  local index = self._list:cursor() or 0
  if self._notified == index then return end
  self._notified = index
  local item = self:selected()
  if item ~= nil then self:_call("on_select", self._spec.on_select, item) end
  if self._selected then self._selected(item) end
end

function Picker:selected()
  if not self._items then return end
  local item = self._items[self._list:cursor()]
  if item and not item._synthetic then return item end
end

function Picker:move(delta)
  if not self._finished and self._move then self._move(delta) end
end

function Picker:submit()
  if not self._finished and self._submit then self._submit() end
end

-- The layout can move the picker across its input while it is open.
-- Keys follow visual direction; :move() always follows result order.
function Picker:_bind(move, submit, complete)
  self._move, self._submit = move, submit
  self._list:win():on("cursor_moved", function() self:_select() end)
  -- A keymap is synchronous even when a burst has exhausted the callback
  -- budget. Resolve the action against the live filter, not a queued edit.
  local function current(action)
    return function(...)
      if self._sync then self._sync() end
      if not self._finished then action(...) end
    end
  end
  local actions = smelt.list.nav(current(function(delta)
    self:move(self._list:reversed() and -delta or delta)
  end))
  actions.submit = current(function() self:submit() end)
  actions.dismiss = function() self:_dismiss() end
  actions.complete = complete and current(complete)
  self._overlay:scope(complete and "picker.prompt" or "picker", actions)
end

local function open_static(picker, spec)
  local items = spec.items
  local list = picker:_open(items, spec.placement, spec)
  list:set_cursor(math.floor(tonumber(spec.selected) or 1))

  picker:_bind(function(delta)
    list:move_cursor(delta)
    picker:_select()
  end, function()
    local index = list:cursor()
    picker:_finish(index and { action = "enter", index = index, item = items[index] } or nil)
  end)
  picker:_select()
end

--- Options accepted by `smelt.picker.new`. Static floating pickers accept
--- `items` and `placement`. Prompt-docked pickers also support ranking,
--- providers, and persistent `on_enter` handling.
---@class smelt.picker.Spec
---@field name? string Stable target for `smelt.ui.source` panels above the list.
---@field items? (string|smelt.picker.Item)[] | fun(): (string|smelt.picker.Item)[] Eager list or lazy producer.
---@field placement? "center"|"bottom"|"cursor"|"prompt_docked" Picker placement. Ranking, providers, and persistent mode use `prompt_docked`.
---@field provider? fun(query: string, limit: integer): smelt.picker.Page Async provider, called again while its page is unfinished.
---@field limit? integer Maximum rows requested from `provider`; defaults to 200.
---@field poll_ms? integer Refresh interval while the provider's page is unfinished.
---@field loading_message? string Row shown while a provider loads; defaults to `"searching…"`.
---@field loading_delay_ms? integer Delay before showing an initial loading row when there are no stale rows to keep.
---@field loading_poll_ms? integer Quiet polling interval before the initial loading row appears.
---@field selected? integer Initial selected row (1-based, clamped); defaults to 1.
---@field on_select? fun(item: string|smelt.picker.Item): nil Fires on every cursor move.
---@field render? fun(item: any): string|smelt.picker.Item Format a display row without changing the original item passed to callbacks. Not called for loading/error rows.
---@field on_enter? fun(item: string|smelt.picker.Item, index: integer): nil Persistent-mode accept handler: Enter calls it and the picker stays open.
---@field rank? fun(items: (string|smelt.picker.Item)[], query: string): integer[] Replace the default ranking, which also highlights matches. Return 1-based indices in display order; invalid indices are ignored.
---@field on_dismiss? fun(): nil Fires on Esc/Ctrl-C.
---@field item_key? fun(item: any): string Stable identity that keeps the selection when rows refresh. Defaults to the item's `id`, or its text.

--- Open a picker and return it at once; `picker:wait()` yields for the
--- choice. Static pickers use any placement. Prompt-docked pickers filter on
--- the prompt text and additionally support custom ranking, async providers,
--- lazy items, and persistent `on_enter`.
---@type fun(spec: smelt.picker.Spec): smelt.picker.Picker
function smelt.picker.new(spec)
  spec = __smelt_internal.options("smelt.picker.Spec", spec)
  local picker = internal.controller(spec)

  local uses_prompt = spec.placement == "prompt_docked"
    or spec.provider ~= nil
    or spec.rank ~= nil
    or spec.on_enter ~= nil
    or type(spec.items) == "function"
  if uses_prompt then
    if spec.placement ~= nil and spec.placement ~= "prompt_docked" then
      error("smelt.picker.new: providers, ranking, and persistent pickers require prompt_docked placement", 2)
    end
    internal.open_prompt(picker, spec)
    return picker
  end

  if type(spec.items) ~= "table" or #spec.items == 0 then
    error("smelt.picker.new: spec.items must be a non-empty table", 2)
  end
  open_static(picker, spec)
  return picker
end
