-- Implements `smelt.picker.new(spec)`. Navigation, selection, and
-- Enter/Esc resolution live here and in `prompt_picker.lua`; Rust provides
-- the overlay window.
--
-- Selection is the buffer cursor, so wheel-scroll naturally pans the list
-- while the highlight tracks the cursor's screen row - same model as the
-- resume/rewind dialogs.

local internal = __smelt_internal.picker
local picker_rows = require("smelt.widgets.picker_rows")

--- Accepted value returned by `picker:wait()`; dismissal returns `nil`.
---@class smelt.picker.Result
---@field index integer 1-based accepted item index.
---@field item any Original item from `spec.items`.
---@field action "enter"|"tab" Accept action. Floating pickers return `"enter"`.

--- An open picker returned by `smelt.picker.new`.
---@class smelt.picker.Picker
---@field wait fun(self: smelt.picker.Picker): smelt.picker.Result? Yield until the user accepts or dismisses and return the choice (`nil` when dismissed or closed). Returns at once if the picker already finished. Call from inside `smelt.spawn(fn)` or a tool's `execute`; cancelling the waiting task closes the picker.
---@field close fun(self: smelt.picker.Picker) Close the picker; `wait()` returns `nil`. Does not call `on_dismiss`.
---@field win fun(self: smelt.picker.Picker): smelt.win.Win? Return the picker window, to restyle it with `win:configure`. `nil` while a provider's first rows load or after the picker finished. Do not rewrite its buffer: the native picker materializes rows as its view scrolls.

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

function Picker:close()
  self:_finish(nil)
end

function Picker:win()
  if self._finished or not self._handle then return nil end
  return self._handle:win()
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
  if self._handle then self._handle:close() end
  self._selection_listeners = {}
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

function Picker:_open(items, placement)
  local views <close> = __smelt_internal.dialog.views()
  local header = views:layout(self._spec.name, self._selection_listeners)
  self._handle = internal.open({ items = items, placement = placement, header = header })
  views:mount(self._handle:win())
  return self._handle
end

function Picker:_select(item)
  if item ~= nil then self:_call("on_select", self._spec.on_select, item) end
  for _, fn in ipairs(self._selection_listeners) do self:_call("on_select", fn, item) end
end

local function open_static(picker, spec)
  local items = spec.items
  local handle = picker:_open(spec.render and picker_rows(items, spec) or items, spec.placement)
  handle:set_selected(math.max(1, math.min(#items, math.floor(tonumber(spec.selected) or 1))))
  local win = handle:win()

  local function selected_item()
    local index = handle:selected()
    if index == nil then return nil, nil end
    return index, items[index]
  end

  local function fire_on_select()
    local _, item = selected_item()
    picker:_select(item)
  end

  local function nav(delta)
    return function()
      handle:move(delta)
      fire_on_select()
    end
  end

  picker:_add(win:key("up",   nav(-1)))
  picker:_add(win:key("down", nav(1)))
  picker:_add(win:key("c-k",  nav(-1)))
  picker:_add(win:key("c-j",  nav(1)))
  picker:_add(win:key("c-p",  nav(-1)))
  picker:_add(win:key("c-n",  nav(1)))

  picker:_add(win:key("enter", function()
    local index, item = selected_item()
    picker:_finish(index and { action = "enter", index = index, item = item } or nil)
  end))

  picker:_add(win:key("esc", function() picker:_dismiss() end))
  picker:_add(win:key("c-c", function() picker:_dismiss() end))

  fire_on_select()
end

--- Options accepted by `smelt.picker.new`. Static floating pickers accept
--- `items` and `placement`. Prompt-docked pickers also support ranking,
--- providers, and persistent `on_enter` handling.
---@class smelt.picker.Spec
---@field name? string Stable target for `smelt.dialog.source` panels above the list.
---@field items? (string|smelt.picker.Item)[] | fun(): (string|smelt.picker.Item)[] Eager list or lazy producer.
---@field placement? "center"|"bottom"|"cursor"|"prompt_docked" Picker placement. Ranking, providers, and persistent mode use `prompt_docked`.
---@field provider? fun(query: string, limit: integer): table Async provider returning `{ items, searching?, scanning?, message?, status? }`.
---@field limit? integer Maximum rows requested from `provider`; defaults to 200.
---@field poll_ms? integer Refresh interval while provider returns `{ scanning = true }` or `{ searching = true }`.
---@field loading_message? string Row shown while a provider loads; defaults to `"searching…"`.
---@field loading_delay_ms? integer Delay before showing an initial loading row when there are no stale rows to keep.
---@field loading_poll_ms? integer Quiet polling interval before the initial loading row appears.
---@field selected? integer Initial selected row (1-based, clamped); defaults to 1.
---@field on_select? fun(item: string|smelt.picker.Item): nil Fires on every cursor move.
---@field render? fun(item: any): string|smelt.picker.Item Format a display row without changing the original item passed to callbacks. Not called for loading/error rows.
---@field on_enter? fun(item: string|smelt.picker.Item, index: integer): nil Persistent-mode accept handler: Enter calls it and the picker stays open.
---@field rank? fun(items: (string|smelt.picker.Item)[], query: string): integer[] Rank the original items. Return 1-based indices in display order; invalid indices are ignored.
---@field on_dismiss? fun(): nil Fires on Esc/Ctrl-C.

--- Open a picker and return it at once; `picker:wait()` yields for the
--- choice. Static pickers use any placement. Prompt-docked pickers filter on
--- the prompt text and additionally support fuzzy ranking, async providers,
--- lazy items, and persistent `on_enter`.
---@type fun(spec: smelt.picker.Spec): smelt.picker.Picker
function smelt.picker.new(spec)
  if type(spec) ~= "table" then
    error("smelt.picker.new: expected table of options", 2)
  end
  if spec.render ~= nil and type(spec.render) ~= "function" then
    error("smelt.picker.new: spec.render must be a function", 2)
  end

  local picker = setmetatable({
    _spec     = spec,
    _regs     = {},
    _selection_listeners = {},
    _waiters  = {},
    _finished = false,
  }, Picker)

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
