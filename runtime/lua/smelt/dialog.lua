-- A dialog owns its windows, bindings and result. Browser pages share an
-- overlay so navigation preserves the user's geometry and the list's state.

local frame = require("smelt.chrome.frame")
local hints = require("smelt.chrome.hints")
local placement = require("smelt.chrome.placement")

smelt.dialog = smelt.dialog or {}

local function report_callback_error(event, err)
  local msg = tostring(err)
  smelt.log.error("dialog.callback_failed", { event = event, error = msg })
  smelt.notify.error("dialog " .. event .. ": " .. msg)
end

smelt.keymap.scope("dialog", {
  desc = "Docked dialogs",
  actions = {
    close  = "Close the dialog",
    expand = "Toggle the expanded dialog layout",
    keys   = "Show this dialog's keys",
  },
  keys = { { "", "<C-o>", "expand" }, { "n", "?", "keys" } },
})

smelt.keymap.scope("dialog.view", {
  desc = "Read-only dialogs",
  extends = "dialog",
  keys = { { "n", "q", "close" } },
})

smelt.keymap.scope("dialog.viewer", {
  desc = "Read-only content viewers",
  extends = "dialog.view",
})

-- Open dialogs, oldest first. `smelt.dialog.current()` returns the last so
-- nested dialogs (e.g. confirm-on-top-of-picker) don't shadow each other.
local dialog_stack, panels = {}, {}

--- Return the topmost modal dialog, or nil. Pass a name to find that dialog
--- or viewer even when embedded in a screen slot and not focused.
---@type fun(name?: string): smelt.dialog.Dialog?
function smelt.dialog.current(name)
  if not name then return dialog_stack[#dialog_stack] end
  for i = #dialog_stack, 1, -1 do
    if dialog_stack[i]._spec.name == name then return dialog_stack[i] end
  end
  return panels[name]
end

local GUTTER = 1

-- ── Menu ──────────────────────────────────────────────────────────────
--
-- `smelt.dialog.menu(items, opts)` builds a selectable list shaped for a
-- small, fixed set of choices: dim ` N. ` numbering, optional description
-- row per item (rendered dim under the label), digit-key shortcuts
-- (`1`..`9`), and 1-based item indices so callers never compute a row stride.
--
-- Items may be strings (label-only) or `{ label, description?, key? }`
-- tables. If any item has a non-empty description every item includes
-- description rows beneath its label. Labels and descriptions wrap to the
-- menu width; navigation always rests on the first label row.
--
-- Shortcuts (`opts.shortcuts`, default `"submit"`):
--   * `"submit"` - pressing the item's digit moves the cursor to it AND
--                  submits it (same as Enter on that row).
--   * `"select"` - digit moves the cursor; Enter still submits.
--   * `false`   - no digit handling; consumers can install their own.
--
-- Submitting calls `opts.on_submit(dialog, { index, item })` with the open
-- dialog; the default resolves it with `{ index, item }`.

local NS_MENU_NUM      = smelt.ns("smelt.dialog.menu.num")
local NS_MENU_SELECTED = smelt.ns("smelt.dialog.menu.selected")
local NS_MENU_DESC     = smelt.ns("smelt.dialog.menu.desc")
local NS_MENU_DISABLED = smelt.ns("smelt.dialog.menu.disabled")

local function wrap_prefixed_text(prefix, text, cont_prefix, width)
  return smelt.text.wrap_prefixed(tostring(text or ""), width or 0, {
    prefix      = prefix,
    cont_prefix = cont_prefix,
  })
end

-- Render `items` into `buf`, applying dim numbering and item metadata for
-- selected-row styling. `has_descriptions` reserves description rows. When
-- `width` is supplied, label and description rows are hard-wrapped into buffer
-- lines so fit-height dialogs grow instead of relying on horizontal panning.
local function render_menu(buf, items, has_descriptions, numbered, width)
  local rendered = {}
  local meta = {}
  local desc_indent = "    "

  for i, it in ipairs(items) do
    local prefix = numbered and string.format(" %d. ", i) or " "
    local cont_prefix = string.rep(" ", smelt.text.width(prefix))
    local label_lines = wrap_prefixed_text(prefix, it.label or "", cont_prefix, width)
    local label_row = #rendered + 1
    local label_spans = {}
    for n, line in ipairs(label_lines) do
      rendered[#rendered + 1] = line
      label_spans[#label_spans + 1] = {
        row     = #rendered,
        start   = n == 1 and #prefix or #cont_prefix,
        end_col = #line,
      }
    end
    local label_last_row = #rendered

    local desc_row, desc_end
    if has_descriptions then
      local desc = it.description or ""
      local desc_lines = wrap_prefixed_text(desc_indent, desc, desc_indent, width)
      desc_row = #rendered + 1
      for _, line in ipairs(desc_lines) do rendered[#rendered + 1] = line end
      desc_end = #(rendered[#rendered] or "")
    end

    meta[i] = {
      label_row      = label_row,
      label_last_row = label_last_row,
      last_row    = #rendered,
      label_start = #prefix,
      label_spans = label_spans,
      label_end   = #(rendered[label_row] or ""),
      desc_row    = desc_row,
      desc_end    = desc_end,
    }
  end

  buf:set_lines(rendered):clear_ns(NS_MENU_NUM):clear_ns(NS_MENU_SELECTED):clear_ns(NS_MENU_DESC):clear_ns(NS_MENU_DISABLED)
  for i, m in ipairs(meta) do
    local item = items[i] or {}
    if item.disabled then
      for row = m.label_row, m.last_row do
        local line = rendered[row] or ""
        if #line > 0 then buf:mark(NS_MENU_DISABLED, row, 0, { end_col = #line, style = { dim = true } }) end
      end
    else
      if numbered and m.label_start > 0 then
        buf:mark(NS_MENU_NUM, m.label_row, 0, { end_col = m.label_start, style = { dim = true } })
      end
      if m.desc_row and m.desc_end and m.desc_end > 0 then
        for row = m.desc_row, m.last_row do
          local line = rendered[row] or ""
          if #line > 0 then buf:mark(NS_MENU_DESC, row, 0, { end_col = #line, style = { dim = true } }) end
        end
      end
    end
  end
  return meta
end

-- Normalize `items` into `{ label, description?, key? }` tables.
local function normalize_items(items)
  local out = {}
  local has_descriptions = false
  for i, it in ipairs(items or {}) do
    local entry
    if type(it) == "string" then
      entry = { label = it }
    elseif type(it) == "table" then
      entry = {}
      for k, v in pairs(it) do entry[k] = v end
      entry.label = entry.label or ""
      if entry.description and entry.description ~= "" then
        has_descriptions = true
      end
    else
      entry = { label = tostring(it) }
    end
    out[i] = entry
  end
  return out, has_descriptions
end

--- Each item displayed in `smelt.dialog.menu`. Strings are also accepted
--- and lifted into this shape automatically.
---@class smelt.dialog.MenuItem
---@field label string Row text after the dim ` N. ` numbering.
---@field description? string Optional second row, rendered dim.
---@field key? string Optional chord that triggers this item (defaults to its 1-based index for items 1..9).
---@field disabled? boolean Render dimmed and skip selection/submission when true.

--- Selection passed to `smelt.dialog.MenuOpts.on_submit`.
---@class smelt.dialog.MenuChoice
---@field index integer 1-based index of the submitted item.
---@field item smelt.dialog.MenuItem The submitted item.

--- Options accepted by `smelt.dialog.menu`.
---@class smelt.dialog.MenuOpts
---@field selected? integer 1-based starting cursor (default 1).
---@field shortcuts? "submit"|"select"|false Digit-key behavior. Default `"submit"`.
---@field numbered? boolean Show the dim ` N. ` prefix (default true).
---@field wrap? boolean Wrap long labels/descriptions to the menu width (default true). Set false to clip long rows.
---@field wrap_width? integer Optional pre-layout width hint. Mounted menus use their resolved content width.
---@field on_submit? fun(dialog: smelt.dialog.Dialog?, choice: smelt.dialog.MenuChoice): any Handle a submitted item. `dialog` is the open dialog, if any. Default resolves it with `{ index, item }`.

--- Selectable menu returned by `smelt.dialog.menu`. Indices are 1-based item
--- indices; disabled items are skipped.
---@class smelt.dialog.Menu
---@field win fun(self: smelt.dialog.Menu): smelt.win.Win Return the menu window, to place in a dialog panel.
---@field cursor fun(self: smelt.dialog.Menu): integer Return the selected item index.
---@field set_cursor fun(self: smelt.dialog.Menu, index: integer): smelt.dialog.Menu Select an item (clamped, skips disabled items). Returns the menu.
---@field selected fun(self: smelt.dialog.Menu): smelt.dialog.MenuItem Return the selected item.
---@field items fun(self: smelt.dialog.Menu): smelt.dialog.MenuItem[] Return the normalized items.
---@field set_items fun(self: smelt.dialog.Menu, items: (string|smelt.dialog.MenuItem)[]): smelt.dialog.Menu Replace the items, keeping the selection on an enabled item. Returns the menu.
---@field size fun(self: smelt.dialog.Menu): integer Return the number of items.
---@field submit fun(self: smelt.dialog.Menu) Submit the selected item, as Enter does.

--- Build a selectable menu for a dialog panel. Place `menu:win()` in the
--- dialog. Submitting an item calls `opts.on_submit(dialog, { index, item })`;
--- the default resolves the dialog with `{ index, item }`.
---@type fun(items: (string|smelt.dialog.MenuItem)[], opts: smelt.dialog.MenuOpts?): smelt.dialog.Menu
function smelt.dialog.menu(items, opts)
  opts = opts or {}
  local normalized, has_descriptions = normalize_items(items)
  if #normalized == 0 then
    normalized = { { label = "" } }
  end
  local numbered  = opts.numbered ~= false
  local shortcuts = opts.shortcuts
  if shortcuts == nil then shortcuts = "submit" end

  local wrap = opts.wrap ~= false
  local initial_wrap_width = tonumber(opts.wrap_width or 0)
  if not initial_wrap_width or initial_wrap_width <= 0 then initial_wrap_width = nil end
  local menu_meta = {}
  local item_count = #normalized

  local function row_of(i)
    local m = menu_meta[i]
    if m and m.label_row then return m.label_row end
    return i
  end
  local function index_of_row(r)
    local row = r or 1
    for i, m in ipairs(menu_meta) do
      if row >= m.label_row and row <= m.last_row then return i end
    end
    return math.max(1, math.min(item_count, row))
  end
  local function enabled(i) return normalized[i] and normalized[i].disabled ~= true end

  local function selectable_index(i, dir)
    if item_count == 0 then return 1 end
    if i < 1 then i = 1 end
    if i > item_count then i = item_count end
    if enabled(i) then return i end

    dir = dir or 1
    for step = 1, item_count - 1 do
      local candidate = i + step * dir
      if candidate >= 1 and candidate <= item_count and enabled(candidate) then return candidate end
    end
    for step = 1, item_count - 1 do
      local candidate = i - step * dir
      if candidate >= 1 and candidate <= item_count and enabled(candidate) then return candidate end
    end
    return i
  end

  local selected = selectable_index(tonumber(opts.selected or 1) or 1, 1)

  local buf = smelt.buf.new()
  local rendered_width
  local function render_current(width)
    menu_meta = render_menu(buf, normalized, has_descriptions, numbered, wrap and width or nil)
    rendered_width = width
  end
  render_current(initial_wrap_width)

  local win = smelt.win.new(buf, {
    surface   = "list",
    pad_left  = GUTTER,
    pad_right = GUTTER,
    scrollbar = false,
    kind      = "list",
    -- Menu metadata already accounts for every rendered row. Soft wrapping
    -- would introduce visual rows that selection and highlights cannot track.
    wrap      = false,
    cursor    = row_of(selected),
  })

  local function place_cursor(index)
    local row = row_of(index)
    local item = menu_meta[index]
    local continuation_rows = item and (item.last_row - item.label_row) or 0
    win:set_cursor(row)
    win:reveal(row, { cursor = false, bottom_padding = continuation_rows })
  end

  local function sync_highlight()
    buf:clear_ns(NS_MENU_SELECTED)
    local m = menu_meta[selected]
    if not m then
      win:set_row_highlights({})
      return
    end
    for _, span in ipairs(m.label_spans or {}) do
      if span.end_col > span.start then
        buf:mark(NS_MENU_SELECTED, span.row, span.start, {
          end_col = span.end_col,
          style = "SmeltAccent",
        })
      end
    end
    win:set_row_highlights({ {
      first = m.label_row,
      last  = m.label_last_row,
      style = "CursorLine",
      mode  = "always",
      width = "full",
    } })
  end
  sync_highlight()

  local function select(index, dir)
    selected = selectable_index(index, dir or 1)
    place_cursor(selected)
    sync_highlight()
  end

  -- Window cursor writes can come from plugins as well as menu bindings.
  -- Read the current row, not the event payload: queued events may precede
  -- a reflow or a newer selection change.
  local function sync_selection()
    local row = win:cursor() or 1
    local index = index_of_row(row)
    if index ~= selected or row ~= row_of(selected) then select(index) end
  end
  win:on("selection_changed", sync_selection)

  win:set_renderer(function()
    local width = win:content_width()
    if width == nil then return end
    sync_selection()
    if wrap and width ~= rendered_width then
      render_current(width)
      sync_highlight()
    end
    place_cursor(selected)
  end)

  local menu = {}
  function menu:win() return win end
  function menu:cursor()
    sync_selection()
    return selected
  end
  function menu:set_cursor(index)
    select(index)
    return self
  end
  function menu:selected() return normalized[self:cursor()] end
  function menu:items() return normalized end
  function menu:set_items(next_items)
    sync_selection()
    local next_has_descriptions
    normalized, next_has_descriptions = normalize_items(next_items)
    if #normalized == 0 then normalized = { { label = "" } } end
    has_descriptions = next_has_descriptions
    item_count = #normalized
    render_current(wrap and win:content_width() or nil)
    select(selected)
    return self
  end
  function menu:size() return item_count end

  local function default_on_submit(dialog, choice)
    if dialog then dialog:resolve(choice) end
  end

  local function submit_at(i)
    if i < 1 or i > item_count or not enabled(i) then return end
    select(i)
    local handler = opts.on_submit or default_on_submit
    local ok, err = pcall(handler, smelt.dialog.current(), { index = i, item = normalized[i] })
    if not ok then report_callback_error("menu submit", err) end
  end

  function menu:submit()
    -- Reject disabled cursor targets before normalizing an external write.
    if not enabled(index_of_row(win:cursor() or 1)) then return end
    sync_selection()
    submit_at(selected)
  end

  local function move(units)
    local target = menu:cursor() + units
    if target < 1 then target = 1 end
    if target > item_count then target = item_count end
    select(target, units < 0 and -1 or 1)
  end
  -- The menu is a `list` that skips disabled items.
  local actions = smelt.list.nav(move)
  actions.first  = function() menu:set_cursor(1) end
  actions.last   = function() menu:set_cursor(item_count) end
  actions.submit = function() menu:submit() end
  win:scope("list", actions)

  -- Digit shortcuts. `key = "X"` on an item overrides its digit binding;
  -- without an override items 1..9 use their 1-based index. Bindings live
  -- on the window so typing digits into a sibling input still inserts the
  -- character.
  if shortcuts then
    local function chord_for(i, item)
      if item.key and item.key ~= "" then return item.key end
      if i <= 9 then return tostring(i) end
      return nil
    end
    for i, item in ipairs(normalized) do
      local chord = chord_for(i, item)
      if chord then
        if shortcuts == "submit" then
          win:key(chord, function() submit_at(i) end)
        else
          win:key(chord, function() menu:set_cursor(i) end)
        end
      end
    end
  end

  return menu
end

-- ── Chrome ────────────────────────────────────────────────────────────

local compose = smelt.ui.composer("dialog", { body = { "body" }, frame = { "header", "body", "footer" } })

--- A `{ key, label }` pair or an action resolved when the hint is drawn.
---@class smelt.ui.Hint
---@field [1]? string Literal key or gesture.
---@field [2]? string Literal label.
---@field action? string Action name. Unbound actions are omitted.
---@field label? string Defaults to the action name.
---@field scope? string Defaults to the host scope.
---@field mode? string Defaults to normal mode.

--- Dialog sizes include the frame. Set `height` or `max_height`, not both.
---@class smelt.dialog.Spec
---@field name? string Stable source target, independent of the display title. Unnamed dialogs do not run sources.
---@field kind? "sheet"|"list"|"view" Sheets fit the content. Lists and views start at 100% height.
---@field title? string|table|fun(): string|table Title text or spans, evaluated on paint.
---@field context? string|table|fun(): string|table|nil Right-aligned text or spans.
---@field hints? smelt.ui.Hint[]|fun(): smelt.ui.Hint[] Shortcuts shown on the statusline while the dialog has focus.
---@field panels? smelt.ui.Panel[] Ordered body panels.
---@field layout? smelt.ui.Node Explicit body instead of `panels`. Place `ui.slot(name)` wherever contributions belong.
---@field focus? smelt.win.Win Window that receives initial focus. Defaults to the first focusable window.
---@field height? any Fixed total view size, including chrome: integer cells, `"N%"`, `"fill"`, or `"fit"`.
---@field max_height? any Maximum root-layout height while fitting content.
---@field min_height? any Minimum root-layout height while fitting content.
---@field blocks_agent? boolean Block the agent loop while the dialog is open. Defaults to `false`.
---@field placement? string `docked`, `page` or `center`. `ui.show` also accepts slots such as `screen.right`.
---@field width? integer|string Total width of a floating dialog.
---@field data? any Context passed to panel factories.
---@field on_select? fun(fn: fun(item: any)): smelt.Reg Selection subscription passed to panel factories as `ctx.on_select`.
---@field resizable? boolean Set `false` to disable the default top-edge resize handle.
---@field scope? string Keymap scope. Use `"dialog"` (default), `"dialog.view"` for `q` to close, or a scope extending either.
---@field actions? table<string, fun(dialog: smelt.dialog.Dialog, event: table?): any> Actions of the dialog's scope by name; returning `false` passes the key on. `close`, `expand` and `keys` are built in.
---@field on_submit? fun(dialog: smelt.dialog.Dialog, event: table?): any Called on Enter in any panel. Without it, Enter leaves the dialog open.
---@field on_dismiss? fun(dialog: smelt.dialog.Dialog): any Called on Esc, Ctrl-C or an outside click. Defaults to closing the dialog.
---@field on_show? fun(dialog: smelt.dialog.Dialog): smelt.Reg? Runs when shown or restored. A returned registration is removed when hidden.
---@field on_close? fun(dialog: smelt.dialog.Dialog): any Runs once on close.

--- An open dialog returned by `smelt.dialog.new`.
---@class smelt.dialog.Dialog
---@field wait fun(self: smelt.dialog.Dialog): any Wait for the result in a task or tool. Cancelling the task closes the dialog.
---@field resolve fun(self: smelt.dialog.Dialog, value: any) Close the dialog and hand `value` to `wait()`. Later calls do nothing.
---@field close fun(self: smelt.dialog.Dialog) Close the dialog; `wait()` returns `nil`.
---@field detail fun(self: smelt.dialog.Dialog, spec: smelt.dialog.Spec) Show new windows in this overlay, or a separate modal if docked or embedded. Esc goes back.
---@field toggle_expanded fun(self: smelt.dialog.Dialog) Toggle the expanded dialog layout.
---@field leaves fun(self: smelt.dialog.Dialog): smelt.win.Win[] Return the dialog's windows in layout order.
---@field focused fun(self: smelt.dialog.Dialog): smelt.win.Win? Return the dialog window that has, or last had, focus.

local Dialog = {}
Dialog.__index = Dialog

local function set_visible(page, shown)
  if page._activity then page._activity:remove(); page._activity = nil end
  if not shown then return end
  if not page._panel and page._focused then page._focused:focus() end
  if not page._spec.on_show then return end
  local ok, reg = pcall(page._spec.on_show, page)
  if not ok then report_callback_error("on_show", reg); return end
  if not reg then return end
  local host = page._overlay
  if page._resolved or (host and host[#host] ~= page) then reg:remove()
  else page._activity = reg end
end

-- Replace only the mounted page. Hidden pages retain their windows and scopes.
local function display(host, page)
  if not host.native:set_layout(page._layout) then return false end
  host.native:scope(page._scope, page._actions)
  return true
end

local function finish(self)
  self._resolved = true
  set_visible(self, false)
  if type(self._spec.on_close) == "function" then
    local ok, err = pcall(self._spec.on_close, self)
    if not ok then report_callback_error("on_close", err) end
  end
  -- Nested dialogs can resolve out of order; remove only this one.
  for i = #dialog_stack, 1, -1 do
    if dialog_stack[i] == self then
      table.remove(dialog_stack, i)
      break
    end
  end
  if self._unhint then self._unhint() end
  if self._panel then
    if panels[self._spec.name] == self then panels[self._spec.name] = nil end
    self._panel:remove()
  elseif self._host then
    self._host:close()
  end
  local waiters = self._waiters
  self._waiters = {}
  for _, id in ipairs(waiters) do smelt.task.resume(id, self._value) end
end

function Dialog:resolve(value)
  if self._resolved then return end
  self._value = value
  local host = self._overlay
  if not host then return finish(self) end

  -- Pop all closing pages before running hooks. Only the mounted page's
  -- windows close with the native overlay; detached windows are ours.
  local closing = {}
  repeat
    local page = table.remove(host)
    page._resolved = true
    closing[#closing + 1] = page
  until page == self
  local previous = host[#host]
  if not previous then host.native:close()
  elseif not display(host, previous) then previous = nil end
  for i, page in ipairs(closing) do
    finish(page)
    if previous or i > 1 then
      for _, win in ipairs(page._leaves) do win:close() end
    end
    page._cleanup()
  end
  if previous and previous == host[#host] then set_visible(previous, true) end
end

function Dialog:close()
  self:resolve(nil)
end

function Dialog:wait()
  if self._resolved then return self._value end
  if not coroutine.isyieldable() then
    error("smelt.dialog.Dialog:wait: call from inside smelt.spawn(fn) or tool.execute", 2)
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

function Dialog:toggle_expanded()
  if self._host and self._host.toggle_expanded then self._host:toggle_expanded() end
end

function Dialog:leaves()
  local out = {}
  for i, win in ipairs(self._leaves) do out[i] = win end
  return out
end

function Dialog:focused()
  for _, win in ipairs(self._leaves) do
    if win:focused() then
      self._focused = win
      return win
    end
  end
  return self._focused
end

local function contains_window(windows, win)
  for _, candidate in ipairs(windows) do
    if candidate == win then return true end
  end
  return false
end

-- The node's window leaves. Paint leaves cannot take focus, so they take no
-- part in the dialog lifecycle.
local function windows(node)
  local out = {}
  for _, leaf in ipairs(smelt.ui.leaves(node)) do
    if leaf.focus then out[#out + 1] = leaf end
  end
  return out
end

local function compose_view(views, spec, place)
  assert(not (spec.layout and spec.panels), "smelt.dialog: use layout or panels, not both")
  local body
  if spec.layout then
    body = views:expand(spec.layout)
  else
    local opts = { panels = spec.panels, fixed = place.height ~= "fit", data = spec.data, on_select = spec.on_select }
    if spec.name then body = views:expand(smelt.ui.slot(spec.name, opts))
    else body = views:panels(nil, opts) end
  end
  -- Removing the last source collapses an embedded viewer like an empty slot.
  if not body and place.mode == "slot" then return nil, {} end
  assert(body and #windows(body) > 0, "smelt.dialog: body must contain a window")
  local layout = compose("body", {
    default = body, parts = { body = body }, data = { name = spec.name, data = spec.data },
  })
  local chrome, parts = frame.wrap(layout, spec, place)
  local view = views:expand(compose("frame", {
    default = chrome, parts = parts,
    data = { title = spec.title, name = spec.name, placement = place.placement or place.slot or place.mode, data = spec.data },
  }))
  local leaves = windows(view)
  local paints = frame.owned(chrome, view)
  if not __smelt_internal.ui.retains(view, body) then
    frame.release(paints)
    error("smelt.dialog: view must retain every body window")
  end

  -- Reject bad options before the host opens: closing a half-built dialog
  -- would destroy the caller's panels and leave the previous dialog covered.
  if spec.focus ~= nil and not contains_window(leaves, spec.focus) then
    frame.release(paints)
    error("smelt.dialog: focus must be a window handle in the composed view", 2)
  end
  return view, leaves, paints
end

local function bindings(dialog, spec)
  local scope = spec.scope or "dialog"
  if type(scope) ~= "string" or scope == "" then
    error("smelt.dialog: scope must be a non-empty string", 2)
  end
  for name, fn in pairs(spec.actions or {}) do
    if type(name) ~= "string" or type(fn) ~= "function" then
      error("smelt.dialog: actions must map names to functions", 2)
    end
  end

  local function call(event, fn, ...)
    local ok, result = pcall(fn, dialog, ...)
    if not ok then
      report_callback_error(event, result)
      return
    end
    return result
  end

  local actions = {
    close  = function() dialog:close() end,
    expand = function() dialog:toggle_expanded() end,
    keys   = function() smelt.cmd.run("/help") end,
  }
  for name, fn in pairs(spec.actions or {}) do
    actions[name] = function(event) return call("action " .. name, fn, event) end
  end

  -- Events fire on the window that emits them (no implicit bubbling), so
  -- dialog-wide handlers register on every window.
  local function bind(win)
    win:on("focus", function() dialog._focused = win end)
    if type(spec.on_submit) == "function" then
      win:on("submit", function(event) call("on_submit", spec.on_submit, event) end)
    end
    win:on("dismiss", function()
      if type(spec.on_dismiss) == "function" then
        call("on_dismiss", spec.on_dismiss)
      else
        dialog:close()
      end
      return true
    end)
    if dialog._panel then __smelt_internal.dialog.panel_scope(win, scope, actions) end
  end
  local function publish(leaves)
    for _, win in ipairs(leaves) do
      if not contains_window(dialog._leaves, win) then bind(win) end
    end
    if not contains_window(leaves, dialog._focused) then dialog._focused = spec.focus end
    dialog._leaves = leaves
  end
  return publish, scope, actions
end

local function mount(dialog, place, host)
  local spec = dialog._spec
  local views <close> = __smelt_internal.ui.views()
  local view, leaves, paints = compose_view(views, spec, place)
  views:own(function() frame.release(paints) end)
  local publish, scope, actions = bindings(dialog, spec)
  if host then
    for _, page in ipairs(host) do
      for _, win in ipairs(leaves) do
        assert(not contains_window(page._leaves, win), "smelt.dialog: details need their own windows")
      end
    end
  end
  local function close() dialog:close() end
  if place.mode == "overlay" then
    dialog._layout, dialog._scope, dialog._actions = view, scope, actions
    dialog._cleanup = views:cleanup()
    if host then
      assert(display(host, dialog), "smelt.dialog: browser closed")
      set_visible(host[#host], false)
    else
      host = { place = place, native = smelt.overlay.new({
        layout = view, on_close = close, modal = place.modal ~= false, blocks_agent = spec.blocks_agent,
        anchor = place.anchor, corner = place.corner, row = place.row, col = place.col,
        target = place.target, attach = place.attach, border = "none", width = place.width,
        height = place.height, min_height = spec.min_height,
        max_height = place.height == "fit" and (spec.max_height or "90%") or nil,
        resizable = place.resizable or spec.resizable == true, scope = scope, actions = actions,
      }) }
    end
    dialog._overlay = host
    table.insert(host, dialog)
  else
    dialog._host = __smelt_internal.dialog.__open({
      layout = view, cleanup = views:cleanup(close), height = place.height,
      min_height = spec.min_height, max_height = spec.max_height,
      blocks_agent = spec.blocks_agent or false, resizable = spec.resizable ~= false,
    })
    dialog._host:scope(scope, actions)
  end
  publish(leaves)
  views:commit()
  table.insert(dialog_stack, dialog)
  dialog._unhint = hints.push(spec.hints, scope)
  set_visible(dialog, true)
end

local function handle(spec)
  assert(not (spec.height and spec.max_height), "smelt.dialog: use `height` (fixed) or `max_height` (fit to content), not both")
  return setmetatable({ _spec = spec, _leaves = {}, _waiters = {} }, Dialog)
end

--- Open a modal interaction immediately. Read the result with `dialog:wait()` in a task.
--- Use `smelt.ui.request` for agent questions and `smelt.ui.show` for optional views.
---@type fun(spec: smelt.dialog.Spec): smelt.dialog.Dialog
function smelt.dialog.new(spec)
  assert(type(spec) == "table", "smelt.dialog.new: expected table of options")
  local place = placement.get(spec.kind, spec)
  assert(place.mode ~= "slot" and place.modal ~= false, "dialogs must be modal")
  local dialog = handle(spec)
  mount(dialog, place)
  return dialog
end

function Dialog:detail(spec)
  local host = self._overlay
  assert(not self._resolved and (not host or host[#host] == self), "smelt.dialog: browser is not active")
  assert(not spec.blocks_agent, "blocking dialogs cannot be details")
  if not host then smelt.dialog.new(spec); return end
  mount(handle(spec), host.place, host)
end

--- Return true to postpone an agent question or tool approval. This check
--- runs again while a request waits. Keep it fast and free of side effects.
--- A user-owned modal or focused viewer always keeps the keyboard.
---@type fun(): boolean
function smelt.dialog.defer()
  local idle = smelt.terminal.key_idle_ms()
  return idle ~= nil and idle < 1500 and not smelt.prompt.is_empty()
end

local function await_user()
  local internal, queued = __smelt_internal.dialog, nil
  if internal.__claim() then return end
  local ok, err = pcall(smelt.task.external, function(id)
    queued = internal.__queue(function() smelt.task.resume(id) end)
  end, { interactive = true })
  if ok then return end
  if queued then internal.__cancel_queued(queued) end
  error(err, 0)
end

local function ask(spec)
  local page = {}
  for key, value in pairs(spec) do page[key] = value end
  page.blocks_agent = true
  return smelt.dialog.new(page):wait()
end

--- Wait until the user stops typing or closes their view, then return `request(ask)`.
--- Build windows inside the callback. Each `ask(spec)` opens a blocking dialog
--- and waits for its result. Call it once per page.
---@type fun(request: fun(ask: fun(spec: smelt.dialog.Spec): any): any): any
function smelt.ui.request(request)
  assert(type(request) == "function", "ui.request: expected a function")
  await_user()
  return request(ask)
end

--- Open a named view using `ui.configure` preferences. Build windows in panel
--- factories so the view can open in a screen slot without taking focus.
---@type fun(spec: smelt.dialog.Spec): smelt.dialog.Dialog
function smelt.ui.show(spec)
  assert(type(spec.name) == "string" and spec.name ~= "", "ui.show requires a name")
  assert(not spec.blocks_agent, "blocking dialogs cannot be viewers")
  spec = smelt.ui.presentation(spec.name, spec)
  if spec.height then spec.max_height = nil end
  local previous = panels[spec.name]
  local view = handle(spec)
  local place = placement.get(spec.kind, spec)
  if place.mode ~= "slot" then
    mount(view, place)
  else
    __smelt_internal.ui.check_placement(spec.name, place.slot)
    -- The host may disappear and come back. Only factories can recreate leaves.
    local function check_layout(node)
      local ok, leaves = pcall(smelt.ui.leaves, node)
      assert(ok and #leaves == 0, "ui.show: create embedded windows inside panel factories")
    end
    if spec.layout then check_layout(spec.layout) end
    for _, panel in ipairs(spec.panels or {}) do
      if type(panel[1]) ~= "function" then check_layout(panel[1]) end
    end
    local publish = bindings(view, spec)
    -- Each mount builds new chrome. The host publishes the leaves of the
    -- mount it accepts, or none once the view leaves the slot; only then
    -- does the last mount's chrome go. A mount it rejects rolls back its own.
    local live, staged = {}, nil
    local function commit(leaves)
      local was_visible = #view._leaves > 0
      publish(leaves)
      if was_visible ~= (#leaves > 0) then set_visible(view, #leaves > 0) end
      if #leaves == 0 then
        frame.release(live)
        live = {}
      elseif staged then
        frame.release(live, staged)
        live, staged = staged, nil
      end
    end
    view._panel = smelt.ui.source(place.slot, spec.name, function()
      return __smelt_internal.ui.nested_layout(spec.name, function(views)
        local node, leaves, paints = compose_view(views, spec, place)
        staged = paints
        views:own(function()
          frame.release(paints, live)
          if staged == paints then staged = nil end
        end)
        return node, leaves
      end, commit)
    end, { height = place.height })
    panels[spec.name] = view
  end
  if previous then previous:close() end
  return view
end
