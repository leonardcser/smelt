-- `smelt.list`: a selectable list window over arbitrary items.
--
-- `smelt.list.new(opts)` owns a buffer and a list window and layers over them
-- the bookkeeping a typical picker needs: a list of arbitrary item tables, a
-- per-item render function, an optional filter, and a single mapping between
-- the cursor row and the original item.
--
-- Usage:
--   local list = smelt.list.new({
--     items = entries,
--     render = function(it)
--       return {
--         text  = string.format("%s%s", string.rep("  ", it.depth or 0), it.label),
--         marks = { { col = 0, opts = { end_col = 8, style = { dim = true } } } },
--       }
--     end,
--     filter = function(it) return it.cwd == current_cwd end,
--     empty_text = "  (no matches)",
--   })
--   smelt.dialog.new({ panels = { { list:win() } } })
--
--   list:set_filter(function(it) ... end)        -- swaps the predicate + refresh
--   list:set_items(items, { key = function(it) return it.id end })
--   list:refresh()                               -- re-derive visible + re-render
--   list:redraw()                                -- re-render rows, keep the cursor
--   local item = list:selected()                 -- or nil
--   list:move_cursor(1)
--
-- Text rendered by `render(item).text` is truncated with `smelt.text.fit`
-- to the window's `content_width()` so long items don't trigger horizontal
-- panning. Return `spans = { { text, style?, syntax? }, ... }` to render the
-- fitted row through `buf:set_lines`, including inline syntax highlighting.
-- The list re-renders automatically when the window is resized.

smelt.list = smelt.list or {}

-- Keys that move a list's selection. Every list window carries the `list`
-- scope; an input that drives a list, such as a
-- picker's filter, carries `list.nav` with actions from `smelt.list.nav`.
smelt.keymap.scope("list.nav", {
  desc = "Lists driven from an input",
  actions = {
    prev      = "Select the previous item",
    next      = "Select the next item",
    page_up   = "Move the selection up a page",
    page_down = "Move the selection down a page",
    half_up   = "Move the selection up half a page",
    half_down = "Move the selection down half a page",
  },
  keys = {
    { "", "<Up>",       "prev"      },
    { "", "<Down>",     "next"      },
    { "", "<C-k>",      "prev"      },
    { "", "<C-j>",      "next"      },
    { "", "<C-p>",      "prev"      },
    { "", "<C-n>",      "next"      },
    { "", "<PageUp>",   "page_up"   },
    { "", "<PageDown>", "page_down" },
    { "", "<C-u>",      "half_up"   },
    { "", "<C-d>",      "half_down" },
  },
})

smelt.keymap.scope("list", {
  desc = "Lists",
  extends = "list.nav",
  actions = {
    first  = "Select the first item",
    last   = "Select the last item",
    submit = "Choose the selected item",
  },
  keys = {
    { "n", "k",      "prev"   },
    { "n", "j",      "next"   },
    { "",  "<Home>", "first"  },
    { "",  "<End>",  "last"   },
    { "",  "<CR>",   "submit" },
  },
})

local steps = { prev = -1, next = 1, page_up = -10, page_down = 10, half_up = -5, half_down = 5 }

-- Actions of the `list.nav` scope. Each calls `move(delta)` with the rows it
-- moves the selection by, the same steps `list` uses. Install them on
-- an input that drives a list: `input:scope("list.nav", smelt.list.nav(move))`.
---@type fun(move: fun(delta: integer)): table<string, fun()>
function smelt.list.nav(move)
  local actions = {}
  for name, delta in pairs(steps) do
    actions[name] = function() move(delta) end
  end
  return actions
end

-- Plain list windows use these actions. Menus can supply their own movement
-- (for example, to skip disabled items) without losing the shared bindings.
local defaults = smelt.list.nav(function(delta) smelt.win.current():move_cursor(delta) end)
function defaults.first() smelt.win.current():set_cursor(1) end
function defaults.last() smelt.win.current():set_cursor(math.maxinteger) end
function defaults.submit() smelt.win.current():submit_row() end
for name, action in pairs(defaults) do
  smelt.keymap.on_action("list", name, action, { fallback = true })
end

local NS = smelt.ns("smelt.list.marks")
local Registry = require("smelt.ui.registry")
local layout_cells = require("smelt.widgets.spans").cells
local extensions = {}

--- Wrap a named list's row renderer. Later extensions run first. Delegate with
--- `next(item, width)` to edit the row before layout or return a replacement.
--- Treat the source item as read-only. Returning nil or raising an error falls
--- back to the previous renderer. Changes apply on the next render.
--- Reusing a name replaces that extension until the registration is removed.
---
--- Built-in lists and their cell names (some cells are conditional):
---
--- - `resume`: tree, title, project, worktree, age
--- - `messages`: icon, source, summary, count, age
--- - `skills`: name, origin, description
--- - `mcp`: icon, name, status, tools, description
--- - `ps`: icon, id, command, status
--- - `subagents`: tree, icon, title, activity, tokens, status
---@type fun(target: string, name: string, fn: fun(next: fun(item: any, width: integer): smelt.list.Row, item: any, width: integer): smelt.list.Row?): smelt.Reg
function smelt.list.extend(target, name, fn)
  assert(type(target) == "string" and target ~= "", "expected a non-empty list name")
  assert(type(fn) == "function", "expected a list renderer")
  if not extensions[target] then
    extensions[target] = Registry.new(function()
      if #extensions[target] == 0 then extensions[target] = nil end
    end)
  end
  return extensions[target]:add({ name = name, fn = fn })
end

-- Snapshot the chain once for the projected range, not once per item.
local function renderer(self)
  local render = self._render
  local group = extensions[self._name]
  if not group then return render end
  for _, entry in ipairs(group) do
    local previous = render
    render = function(item, width)
      local ok, row = pcall(entry.fn, previous, item, width)
      if ok and type(row) == "table" then return row end
      -- Report once per registration, not once per row or live refresh.
      if not entry.reported and (not ok or row ~= nil) then
        entry.reported = true
        local reason = ok and "expected a row or nil" or tostring(row)
        smelt.notify.error("List " .. self._name .. "." .. entry.name .. ": " .. reason)
      end
      return previous(item, width)
    end
  end
  return render
end

local List = {}
List.__index = List

local function clone_marks(marks)
  if not marks then return nil end
  local out = {}
  for i, m in ipairs(marks) do out[i] = m end
  return out
end

local function fit_spans(spans, width)
  local fitted = {}
  local remaining = width
  for _, span in ipairs(spans) do
    if remaining <= 0 then break end
    local text = span.text or ""
    local cells = smelt.text.width(text)
    if cells > remaining then
      text = smelt.text.fit(text, remaining)
      cells = remaining
    end
    if text ~= "" then
      fitted[#fitted + 1] = { text = text, style = span.style, syntax = span.syntax }
    end
    remaining = remaining - cells
  end
  if remaining > 0 then
    fitted[#fitted + 1] = { text = string.rep(" ", remaining) }
  end
  return fitted
end

local function map_index(self, index)
  return self._reversed and #self._visible + 1 - index or index
end

local function render_range(self, first, last)
  local buf = self._buf
  buf:clear_ns(NS)
  local width = self._win:content_width()
  local lines = {}
  -- Projection needs the row count for sizing and selection before first paint.
  if not width or width <= 0 then
    for i = 1, last - first + 1 do lines[i] = "" end
    return buf:set_lines(lines)
  end
  local visible = self._visible
  local render = renderer(self)
  local pad = self._row_offset
  local row_marks = {}
  for i = 1, pad do lines[i] = "" end
  for i = first, last - pad do
    local row = pad + i - first + 1
    local rendered
    if #visible == 0 then
      rendered = { spans = { { text = self._empty_text, style = { dim = true } } } }
    else
      rendered = render(visible[map_index(self, i)], width) or {}
    end
    if rendered.cells then
      lines[row] = layout_cells(width, rendered.cells, rendered.gap)
    elseif rendered.spans then
      lines[row] = fit_spans(rendered.spans, width)
    else
      lines[row] = smelt.text.fit(rendered.text or "", width)
    end
    row_marks[row] = clone_marks(rendered.marks)
  end
  buf:set_lines(lines)
  for row = 1, #lines do
    local marks = row_marks[row]
    if marks then
      for _, m in ipairs(marks) do
        buf:mark(NS, row, m.col or 0, m.opts or {})
      end
    end
  end
end

local function render_visible(self, index)
  local count = #self._visible
  local selectable = count > 0
  if self._selectable ~= selectable then
    self._selectable = selectable
    self._win:configure({ selection_highlight = selectable })
  end
  local height = (self._win:rect() or {}).height or 0
  local reversed = self._reverse and self._reverse(self._win) or false
  local rows = math.max(count, 1)
  local pad = self._anchor == "bottom" and math.max(0, height - rows) or 0
  local restore = index and (height ~= self._height or reversed ~= self._reversed or pad ~= self._row_offset)
  self._height, self._reversed, self._row_offset = height, reversed, pad

  -- Reveal the selection before choosing a slice, never on scroll alone.
  -- Padded lists fit in full, and their new rows only exist after projection.
  if restore and pad == 0 then self:set_cursor(index) end
  self._win:project_rows(rows + pad, function(first, last)
    render_range(self, first, last)
  end)
  if restore and pad > 0 then self:set_cursor(index) end
end

local function rederive_visible(self)
  if not self._filter then
    self._visible = self._items
    return
  end
  local out = {}
  for _, it in ipairs(self._items) do
    if self._filter(it) then table.insert(out, it) end
  end
  self._visible = out
end

function List:win()
  return self._win
end

function List:refresh()
  rederive_visible(self)
  render_visible(self)
  self:set_cursor(1)
end

function List:set_items(items, opts)
  local key = opts and opts.key
  if key ~= nil and type(key) ~= "function" then
    error("smelt.list: opts.key must be a function", 2)
  end
  local selected = key and self:selected()
  local selected_key = selected and key(selected)
  self._items = items or {}
  self:refresh()
  if selected_key == nil then return end
  for i, item in ipairs(self._visible) do
    if key(item) == selected_key then
      self:set_cursor(i)
      return
    end
  end
end

function List:set_empty_text(text)
  if text == self._empty_text then return end
  self._empty_text = text
  if #self._visible == 0 then render_visible(self) end
end

function List:set_filter(fn)
  self._filter = fn
  self:refresh()
end

function List:set_render(fn)
  if type(fn) ~= "function" then
    error("smelt.list: render must be a function", 2)
  end
  self._render = fn
  self:redraw()
end

function List:redraw()
  render_visible(self)
end

function List:visible()
  return self._visible
end

function List:size()
  return #self._visible
end

function List:cursor()
  local n = #self._visible
  if n == 0 then return nil end
  local row = self._win:cursor() or 1
  return map_index(self, math.max(1, math.min(n, row - self._row_offset)))
end

function List:selected()
  local index = self:cursor()
  if not index then return nil end
  return self._visible[index]
end

function List:set_cursor(index)
  local n = #self._visible
  if n == 0 then
    self._win:set_cursor(self._row_offset + 1)
    return
  end
  local clamped = math.max(1, math.min(n, index or 1))
  self._win:set_cursor(self._row_offset + map_index(self, clamped))
end

function List:reversed()
  return self._reversed
end

function List:move_cursor(delta)
  local index = self:cursor()
  if not index then return end
  self:set_cursor(index + delta)
end

--- Extmark attached to one rendered list row.
---@class smelt.list.Mark
---@field col? integer 0-based byte column for the mark.
---@field opts? smelt.buf.MarkOpts Mark/highlight options.

--- One column of a structured list row. Widths are in display cells.
---@class smelt.list.Cell
---@field name? string Semantic name for extensions.
---@field text string Text of the column.
---@field style? smelt.Style|string Highlight applied to the text.
---@field w? integer Fixed width. Defaults to the text width.
---@field max? integer Cap the natural text width without padding shorter labels. Ignored for fixed or flexible columns.
---@field flex? boolean Share remaining space equally with other flexible columns, ignoring `w`.
---@field min? integer Hide this column below this row width.
---@field align? "left"|"right" Text alignment. Defaults to left.
---@field nogap? boolean Omit the gap before this column.
---@field cut? "left"|"right" Which end to truncate. Defaults to right.
---@field highlight? fun(text: string): integer[][] Sorted disjoint match ranges, as zero-based start and exclusive end bytes on grapheme boundaries.

--- Return one of `cells`, `spans` or `text`, optionally with marks.
---@class smelt.list.Row
---@field cells? smelt.list.Cell[] Columns laid out after extensions run.
---@field gap? integer Space between columns. Defaults to 2.
---@field text? string Plain row text.
---@field spans? smelt.Span[] Styled spans for the row.
---@field marks? smelt.list.Mark[] Extmarks to apply after rendering.

--- Options accepted by `list:set_items`.
---@class smelt.list.SetItemsOpts
---@field key? fun(item: any): any Identity of an item. When given, the selection stays on the item with the same key if it is still visible.

--- Structured list returned by `smelt.list.new`. Cursor indices are 1-based
--- positions among the visible items.
---@class smelt.list.List
---@field win fun(self: smelt.list.List): smelt.win.Win Return the list window, to place in a dialog panel or layout.
---@field refresh fun(self: smelt.list.List) Re-apply the filter, render visible rows, and move the cursor to the first item.
---@field set_items fun(self: smelt.list.List, items: any[]?, opts: smelt.list.SetItemsOpts?) Replace the source items and refresh the list. With `opts.key`, keep the selected item selected.
---@field set_filter fun(self: smelt.list.List, fn: (fun(item: any): boolean)?) Replace or clear the filter predicate and refresh the list.
---@field set_render fun(self: smelt.list.List, fn: fun(item: any, width: integer): smelt.list.Row) Replace the row renderer and redraw the current visible items.
---@field redraw fun(self: smelt.list.List) Render the visible rows again, keeping the cursor. Use it when state the renderer reads changes.
---@field set_empty_text fun(self: smelt.list.List, text: string) Replace the placeholder and redraw it if the list is empty.
---@field visible fun(self: smelt.list.List): any[] Return the filtered items in display order.
---@field size fun(self: smelt.list.List): integer Return the number of visible items.
---@field reversed fun(self: smelt.list.List): boolean Whether rows are currently displayed in reverse order.
---@field cursor fun(self: smelt.list.List): integer? Return the selected visible-item index, or `nil` when empty.
---@field set_cursor fun(self: smelt.list.List, index: integer) Select the visible item at `index`, clamped.
---@field move_cursor fun(self: smelt.list.List, delta: integer) Move the selection by `delta` items, clamped to the visible list.
---@field selected fun(self: smelt.list.List): any Return the selected source item, or `nil` when empty.

--- Options accepted by `smelt.list.new`.
---@class smelt.list.Opts
---@field name? string Opt into `smelt.list.extend` for this target.
---@field items? any[] Initial item set. Replace it with `:set_items(...)`.
---@field render fun(item: any, width: integer): smelt.list.Row Render a visible row once the window has a positive content width in cells.
---@field filter? fun(item: any): boolean Predicate re-run on `:set_filter` / `:refresh`.
---@field empty_text? string Placeholder line shown when no row passes the filter.
---@field reverse? fun(win: smelt.win.Win): boolean Reverse display order without changing logical indices. Evaluated at render time.
---@field anchor? "top"|"bottom" Render short lists at the top or bottom of the viewport. Defaults to "top".
---@field surface? string Window surface. Defaults to `"list"`; use `"list_inert"` for a list driven from an input.
---@field pad_left? integer Left padding in cells. Defaults to 1.
---@field pad_right? integer Right padding in cells. Defaults to 1.
---@field hide_cursor? boolean Hide the terminal cursor while the list has focus.

-- Build a structured list with its own buffer and list window.
-- `opts.render(item, width)` returns `cells`, `spans` or `text` for an
-- entry in `opts.items`. The optional `opts.filter(item)` runs
-- whenever `:set_filter` / `:refresh` fires. `opts.empty_text` shows when no
-- row passes the filter. `opts.anchor = "bottom"` pads short result sets
-- above the rows so filtered pickers stay pinned to the bottom of their
-- viewport. Long rows clip instead of wrapping so each item stays one row.
---@type fun(opts: smelt.list.Opts): smelt.list.List
function smelt.list.new(opts)
  if type(opts) ~= "table" then
    error("smelt.list.new: expected options table", 2)
  end
  if type(opts.render) ~= "function" then
    error("smelt.list.new: opts.render must be a function", 2)
  end

  if opts.name ~= nil then
    assert(type(opts.name) == "string" and opts.name ~= "", "expected a non-empty list name")
  end

  local buf = smelt.buf.new()
  local win = smelt.win.new(buf, {
    surface     = opts.surface or "list",
    pad_left    = opts.pad_left or 1,
    pad_right   = opts.pad_right or 1,
    kind        = "list",
    wrap        = false,
    hide_cursor = opts.hide_cursor,
  })
  local self = setmetatable({
    _name       = opts.name,
    _win        = win,
    _buf        = buf,
    _render     = opts.render,
    _filter     = opts.filter,
    _reverse    = opts.reverse,
    _items      = opts.items or {},
    _visible    = {},
    _empty_text = opts.empty_text or "  (no items)",
    _anchor     = opts.anchor or "top",
    _row_offset = 0,
  }, List)
  self:refresh()
  win:set_renderer(function() render_visible(self, self:cursor()) end)
  return self
end
