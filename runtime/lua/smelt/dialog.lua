-- `smelt.dialog`: root-docked modal interactions.
--
-- A dialog replaces the composer block at the bottom of the root layout, keeping
-- the transcript visible above it. For centered viewers and other floating
-- content, use `smelt.overlay` directly.
--
-- The dialog primitive does not know what's inside it. Consumers build their own
-- windows (with `smelt.dialog.text`, `smelt.dialog.menu`, `smelt.input.new`,
-- `smelt.list.new` or `smelt.win.new`) and pass them, or `smelt.ui` nodes
-- holding them, in `spec.panels`. A dialog handles only:
--   1. Mounting the panel tree in the root composer with a top border.
--   2. Setting and containing focus.
--   3. Putting the dialog in a keymap scope and implementing its actions.
--   4. Bridging Submit/Dismiss events to callbacks.
--   5. Its result: `dialog:wait()` yields until `dialog:resolve(value)`.
--
-- Keys (important):
--   - A dialog belongs to the keymap scope `spec.scope` (default `"dialog"`)
--     and implements `spec.actions`, so its keys work whichever panel has
--     focus and users can rebind them. Declare the scope with
--     `smelt.keymap.scope(name, { extends = "dialog", ... })` to keep the
--     built-in `close` and `expand` actions; `<C-o>` runs `expand`.
--   - `"dialog.view"` adds `q` to close for read-only dialogs, and
--     `"dialog.viewer"` also closes on `?`.
--   - To bind a key on one panel only, use `win:key(key, fn)`. Example: the
--     confirm dialog binds `tab` only on the options window (jump into the
--     reason input) and `esc` only on the reason input (pop focus back to the
--     options instead of dismissing the dialog).
--
-- Nested dialogs stack; `smelt.dialog.current()` returns the topmost, so
-- window-level `win:key(...)` callbacks can reach the dialog they run in.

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
  },
  keys = { { "", "<C-o>", "expand" } },
})

smelt.keymap.scope("dialog.view", {
  desc = "Read-only dialogs",
  extends = "dialog",
  keys = { { "n", "q", "close" } },
})

smelt.keymap.scope("dialog.viewer", {
  desc = "Read-only content viewers",
  extends = "dialog.view",
  keys = { { "n", "?", "close" } },
})

-- Open dialogs, oldest first. `smelt.dialog.current()` returns the last so
-- nested dialogs (e.g. confirm-on-top-of-picker) don't shadow each other.
local dialog_stack = {}

--- Return the topmost open dialog, or `nil` if none is open. Use it inside
--- window-level `win:key(...)` callbacks, which do not receive the dialog.
---@type fun(): smelt.dialog.Dialog?
function smelt.dialog.current()
  return dialog_stack[#dialog_stack]
end

-- ── Leaf constructors ─────────────────────────────────────────────────
--
-- Leaves add a one-cell gutter on the left and right so labels, menus, and
-- text never sit flush against the frame. Text leaves can opt out for
-- full-width previews, where padding would steal columns and create
-- horizontal overflow.
--
-- Scrollbars: text leaves inherit the default `scrollbar = true` from
-- `smelt.win.new` so a thumb appears when content overflows. Menus opt out -
-- the selection cursor and key nav already convey position.

local GUTTER = 1

local function split_lines(text)
  if text == "" then return { "" } end
  local out = {}
  for line in tostring(text):gmatch("([^\n]*)\n?") do
    if line == "" and #out > 0 and out[#out] == "" then break end
    table.insert(out, line)
  end
  if #out == 0 then out = { "" } end
  return out
end

--- Options accepted by `smelt.dialog.text`. Give one content source: `text`,
--- `markdown`, `lines` or `buf`.
---@class smelt.dialog.TextOpts
---@field text? string Plain text; newlines split rows.
---@field markdown? string Markdown source, rendered.
---@field lines? (string|smelt.Span[])[] Rows as strings or styled span lists, as `buf:set_lines` takes them.
---@field buf? smelt.buf.Buf Live buffer the caller keeps updating.
---@field interactive? boolean Focusable with vim keys (when vim mode is on). Defaults to `false`.
---@field wrap? boolean Soft-wrap long rows. Defaults to `true`; pass `false` for pre-styled content at its intrinsic width.
---@field surface? string Window surface. Defaults to `"readonly_text"` when interactive, else `"selectable_text"`.
---@field pad_left? integer Left padding in cells. Defaults to the 1-cell dialog gutter.
---@field pad_right? integer Right padding in cells. Defaults to the 1-cell dialog gutter.

--- Build a read-only text window for a dialog panel from plain text, markdown,
--- styled lines or a live buffer.
---@type fun(opts: smelt.dialog.TextOpts?): smelt.win.Win
function smelt.dialog.text(opts)
  opts = opts or {}
  local buf = opts.buf
  if not buf then
    if opts.markdown ~= nil then
      buf = smelt.buf.new({ mode = "markdown", readonly = true })
      buf:set_source(opts.markdown)
    else
      buf = smelt.buf.new({ readonly = true })
      if opts.lines then
        buf:set_lines(opts.lines)
      elseif opts.text and opts.text ~= "" then
        buf:set_lines(split_lines(opts.text))
      end
    end
  end
  local interactive = opts.interactive == true
  local surface = opts.surface
  if surface == nil then surface = interactive and "readonly_text" or "selectable_text" end
  return smelt.win.new(buf, {
    surface     = surface,
    vim_enabled = (interactive and smelt.settings.vim) and true or false,
    pad_left    = opts.pad_left or GUTTER,
    pad_right   = opts.pad_right or GUTTER,
    wrap        = opts.wrap,
  })
end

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

local function copy_title_span(span)
  if type(span) == "string" then
    return { text = span, style = { dim = true } }
  end
  if type(span) ~= "table" then return span end
  local out = {}
  for k, v in pairs(span) do out[k] = v end
  out.style = smelt.style.merge(span.style or {}, { dim = true })
  return out
end

--- Return a title spec styled for dialog/window chrome. Use this for frames,
--- raw overlays or layout leaves that should match dialog title treatment;
--- `smelt.dialog.compose` applies it to the dialog title.
---@type fun(title: string|table, opts?: { pad?: boolean }): table|string|nil
function smelt.dialog.title(title, opts)
  opts = opts or {}
  if title == nil or title == "" then return title end

  local spans
  if type(title) == "string" then
    spans = { { text = title, style = { dim = true } } }
  elseif type(title) == "table" then
    if title.text ~= nil then
      spans = { copy_title_span(title) }
    elseif #title > 0 then
      spans = {}
      for _, span in ipairs(title) do spans[#spans + 1] = copy_title_span(span) end
    else
      return title
    end
  else
    return title
  end

  if opts.pad then
    table.insert(spans, 1, { text = " " })
    spans[#spans + 1] = { text = " " }
  end
  return spans
end

--- Compose a dialog's body with its chrome. Override this ordinary Lua function
--- to restyle or recompose dialogs, including built-in dialogs, without
--- replacing their focus, keymaps or lifecycle. The returned layout must
--- retain every body window; additional windows participate in the modal lifecycle.
--- Overrides affect future dialogs. Sizes apply to the complete returned view.
---@type fun(body: smelt.ui.Node, spec?: smelt.dialog.Spec): smelt.ui.Node
function smelt.dialog.compose(body, spec)
  spec = spec or {}
  return smelt.ui.frame(body, {
    border = spec.border or { top = "SmeltAccent" },
    title = smelt.dialog.title(spec.title, { pad = true }),
  })
end

-- ── Dialog ────────────────────────────────────────────────────────────

--- One body panel inside a dialog: `{ win_or_node, height? }`. The first
--- element is a window or a `smelt.ui` node; wrap it in `smelt.ui.frame` for a
--- border or title.
---@class smelt.dialog.Panel
---@field [1] smelt.win.Win|smelt.ui.Node|(fun(ctx: smelt.dialog.SourceContext): smelt.win.Win|smelt.ui.Node) Panel content. Use a factory for replaceable panels so skipped windows are never allocated.
---@field name? string Expose this factory as a replaceable source in a named dialog. Leave required controls unnamed.
---@field height? any Integer cells, `"N%"`, `"fill"`, or `"fit"`. Defaults to `"fit"` unless `height` is set on the dialog. A lone panel without `height` is the whole body and follows the dialog's size.

--- Options accepted by `smelt.dialog.new`.
--- Dialogs fit their content by default while preserving transcript context.
--- Sizes describe the complete composed view, including chrome, just like overlays.
--- Pick one of `height` or `max_height`; setting both raises.
---@class smelt.dialog.Spec
---@field name? string Stable source target, independent of the display title. Unnamed dialogs do not run sources.
---@field title? string|table Title rendered in the chrome row.
---@field panels? smelt.dialog.Panel[] Ordered body panels.
---@field bottom_panels? smelt.dialog.Panel[] Panels pinned to the bottom when the dialog has surplus height; extra height is placed between them and `panels`.
---@field bottom_gap? integer Minimum blank rows between `panels` and `bottom_panels` (default 0).
---@field focus? smelt.win.Win Window that receives initial focus. Defaults to the first focusable window.
---@field height? any Fixed total view size, including chrome: integer cells, `"N%"`, `"fill"`, or `"fit"`.
---@field max_height? any Maximum root-layout height while fitting content.
---@field min_height? any Minimum root-layout height while fitting content.
---@field blocks_agent? boolean Block the agent loop while the dialog is open. Defaults to `false`.
---@field border? table Top border style override passed to `smelt.dialog.compose`; defaults to `{ top = "SmeltAccent" }`.
---@field resizable? boolean Set `false` to disable the default top-edge resize handle.
---@field scope? string Keymap scope of the dialog, default `"dialog"`. Use `"dialog.view"` for read-only dialogs that close on `q`, `"dialog.viewer"` to also close on `?`, or a scope declared with `smelt.keymap.scope` that extends one of them.
---@field actions? table<string, fun(dialog: smelt.dialog.Dialog, event: table?): any> Actions of the dialog's scope by name; returning `false` passes the key on. `close` and `expand` are built in.
---@field on_submit? fun(dialog: smelt.dialog.Dialog, event: table?): any Called on Enter in any panel. Without it, Enter leaves the dialog open.
---@field on_dismiss? fun(dialog: smelt.dialog.Dialog): any Called on Esc, Ctrl-C or an outside click. Defaults to closing the dialog.
---@field on_close? fun(dialog: smelt.dialog.Dialog): any Called once when the dialog resolves or closes.

--- An open dialog returned by `smelt.dialog.new`.
---@class smelt.dialog.Dialog
---@field wait fun(self: smelt.dialog.Dialog): any Yield until the dialog resolves and return its value (`nil` when closed). Returns at once if it already resolved. Call from inside `smelt.spawn(fn)` or a tool's `execute`; cancelling the waiting task closes the dialog.
---@field resolve fun(self: smelt.dialog.Dialog, value: any) Close the dialog and hand `value` to `wait()`. Later calls do nothing.
---@field close fun(self: smelt.dialog.Dialog) Close the dialog; `wait()` returns `nil`.
---@field toggle_expanded fun(self: smelt.dialog.Dialog) Toggle the expanded dialog layout.
---@field leaves fun(self: smelt.dialog.Dialog): smelt.win.Win[] Return the dialog's windows in layout order.
---@field focused fun(self: smelt.dialog.Dialog): smelt.win.Win? Return the dialog window that has, or last had, focus.

local Dialog = {}
Dialog.__index = Dialog

function Dialog:resolve(value)
  if self._resolved then return end
  self._resolved = true
  self._value = value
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
  self._host:close()
  local waiters = self._waiters
  self._waiters = {}
  for _, id in ipairs(waiters) do smelt.task.resume(id, value) end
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
  self._host:toggle_expanded()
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

-- A panel's content as a node: windows become leaves, nodes pass through.
local function panel_node(content)
  local ok, node = pcall(smelt.ui.leaf, content)
  if ok then return node end
  return content
end

--- Context for one opening of a dialog or picker.
---@class smelt.dialog.SourceContext
---@field name string Dialog or picker name.
---@field provider? string Configured provider name of the active model.
---@field model? string Active model name.
---@field builtin? fun(): smelt.win.Win|smelt.ui.Node Wrap or reorder the original panel. Calls within one factory share the same panel.
---@field on_select? fun(fn: fun(item: any)) Pickers only. Subscribe to the initial selection and subsequent changes until close.

local sources = {}

local function register_source(target, name, fn, opts)
  assert(type(target) == "string" and target ~= "", "expected a dialog name")
  assert(type(name) == "string" and name ~= "", "expected a source name")
  local order = opts and opts.order
  assert(order == nil or (type(order) == "number" and order == order), "expected a numeric order")
  local group = sources[target] or {}
  sources[target] = group
  local entry = { name = name, fn = fn, order = order }
  group[#group + 1] = entry
  return smelt.reg.new(function()
    for i, candidate in ipairs(group) do
      if candidate == entry then table.remove(group, i); break end
    end
    if #group == 0 then sources[target] = nil end
  end)
end

--- Add or replace a named body panel on future opens. Panels sort by ascending
--- order, then registration order. Built-ins have orders 10, 20, ...; replacements
--- inherit their position and additions default to the end, before pinned controls.
--- For each name, try registrations newest first. Returning nil or throwing lets
--- the next one run, down to the built-in. The handle removes just this registration.
---@type fun(target: string, name: string, fn: fun(ctx: smelt.dialog.SourceContext): smelt.win.Win|smelt.ui.Node|nil, opts?: { order: number? }): smelt.Reg
function smelt.dialog.source(target, name, fn, opts)
  assert(type(fn) == "function", "smelt.dialog.source: expected a function")
  return register_source(target, name, fn, opts)
end

--- Hide earlier registrations and the built-in for this name on future opens.
--- Remove the returned registration to reveal them again.
---@type fun(target: string, name: string): smelt.Reg
function smelt.dialog.remove(target, name)
  return register_source(target, name, false)
end

-- A <close> guard owns constructed views until the host mounts successfully.
-- After that, closing the host window releases them, including on external close.
local Views = {}
Views.__index = Views

function __smelt_internal.dialog.views()
  return setmetatable({}, Views)
end

function Views:__close()
  if not self.mounted then
    for _, owner in ipairs(self) do owner:remove() end
  end
end

function Views:mount(win)
  if #self == 0 then return end
  local owner = smelt.reg.compose(table.unpack(self))
  win:on("close", function() owner:remove() end)
  self.mounted = true
end

local function build_source(entry, target, active, builtin, listeners)
  local ctx = { name = target, provider = active.provider, model = active.model }
  if builtin then
    local original
    ctx.builtin = function()
      if not original then original = builtin(ctx) end
      return original
    end
  end
  local callbacks = {}
  if listeners then
    ctx.on_select = function(fn)
      assert(type(fn) == "function", "on_select expects a function")
      callbacks[#callbacks + 1] = fn
    end
  end
  local ok, node, owner = pcall(__smelt_internal.ui.build_view, function()
    local content = entry.fn(ctx)
    if content ~= nil then return panel_node(content) end
  end, ctx)
  if not ok then
    report_callback_error(target .. "." .. entry.name, node)
  elseif node then
    for _, fn in ipairs(callbacks) do listeners[#listeners + 1] = fn end
    return node, owner
  end
end

function Views:panels(target, panels, listeners)
  local group = sources[target] or {}
  local slots, named = {}, {}
  for i, panel in ipairs(panels) do
    local slot = { order = i * 10, sequence = i, height = panel.height }
    if panel.name then
      assert(type(panel[1]) == "function", "named panels require a factory")
      assert(not named[panel.name], "duplicate panel name: " .. panel.name)
      named[panel.name] = slot
    end
    if type(panel[1]) == "function" then
      slot[1] = { name = panel.name or tostring(i), fn = panel[1] }
      slot.builtin = panel[1]
    else
      slot.content = panel[1]
    end
    slots[i] = slot
  end
  for i, entry in ipairs(group) do
    local slot = named[entry.name]
    if not slot then
      slot = { order = math.huge, sequence = #panels + i, height = "fit" }
      named[entry.name] = slot
      slots[#slots + 1] = slot
    end
    slot[#slot + 1] = entry
  end

  local active = smelt.model.capabilities() or {}
  local out = {}
  for _, slot in ipairs(slots) do
    for i = #slot, 1, -1 do
      local entry = slot[i]
      if not entry.fn then break end
      local node, owner = build_source(entry, target, active, i > 1 and slot.builtin, listeners)
      if node then
        self[#self + 1] = owner
        slot.content = node
        slot.order = entry.order or slot.order
        break
      end
    end
    if slot.content then out[#out + 1] = { slot.content, height = slot.height, order = slot.order, sequence = slot.sequence } end
  end
  table.sort(out, function(a, b)
    if a.order == b.order then return a.sequence < b.sequence end
    return a.order < b.order
  end)
  return out
end

local function build_body(spec, views)
  local top_panels = spec.panels or {}
  if spec.name then top_panels = views:panels(spec.name, top_panels) end
  local bottom_panels = spec.bottom_panels or {}
  if #top_panels == 0 and #bottom_panels == 0 then
    error("smelt.dialog: panels or bottom_panels must be non-empty", 3)
  end
  local lone = top_panels[1] or bottom_panels[1]
  if #top_panels + #bottom_panels == 1 and type(lone) == "table" and lone[1] ~= nil and lone.height == nil then
    return panel_node(lone[1])
  end
  local fit_mode = spec.max_height ~= nil or spec.height == nil
  local default_panel_height = fit_mode and "fit" or nil

  local function items(panels, start_index)
    local out = {}
    for i, panel in ipairs(panels) do
      if type(panel) ~= "table" or panel[1] == nil then
        error("smelt.dialog: panel " .. (start_index + i - 1) .. " requires a window or node", 3)
      end
      out[i] = { panel_node(panel[1]), height = panel.height or default_panel_height }
    end
    return out
  end

  local top_items = items(top_panels, 1)
  local bottom_items = items(bottom_panels, #top_panels + 1)
  if #top_items > 0 and #bottom_items > 0 then
    return smelt.ui.vbox({
      { smelt.ui.vbox(top_items),    height = "fit" },
      { smelt.ui.vbox(bottom_items), height = "fit" },
    }, { gap = spec.bottom_gap or 0, justify = "space-between" })
  end
  return smelt.ui.vbox(#top_items > 0 and top_items or bottom_items)
end

-- Pickers and centered modals keep their own controls and layout host.
function Views:layout(name, listeners)
  if not sources[name] then return end
  local panels = self:panels(name, {}, listeners)
  if #panels > 0 then return build_body({ panels = panels }) end
end

--- Open a dialog docked in place of the composer and return it at once. Read
--- its result with `dialog:wait()` inside a task, or drive it from callbacks.
---@type fun(spec: smelt.dialog.Spec): smelt.dialog.Dialog
function smelt.dialog.new(spec)
  if type(spec) ~= "table" then
    error("smelt.dialog.new: expected table of options", 2)
  end
  if spec.height ~= nil and spec.max_height ~= nil then
    error("smelt.dialog: use `height` (fixed) or `max_height` (fit to content), not both", 2)
  end

  local views <close> = __smelt_internal.dialog.views()
  local body = build_body(spec, views)
  local required = windows(body)
  if #required == 0 then error("smelt.dialog: body must contain a window", 2) end
  local view = smelt.dialog.compose(body, spec)
  local leaves = windows(view)
  for _, win in ipairs(required) do
    if not contains_window(leaves, win) then
      error("smelt.dialog.compose: view must retain every body window", 2)
    end
  end

  -- Reject bad options before the host opens: closing a half-built dialog
  -- would destroy the caller's panels and leave the previous dialog covered.
  if spec.focus ~= nil and not contains_window(leaves, spec.focus) then
    error("smelt.dialog: focus must be a window handle in the composed view", 2)
  end
  local scope = spec.scope or "dialog"
  if type(scope) ~= "string" or scope == "" then
    error("smelt.dialog: scope must be a non-empty string", 2)
  end
  for name, fn in pairs(spec.actions or {}) do
    if type(name) ~= "string" or type(fn) ~= "function" then
      error("smelt.dialog: actions must map names to functions", 2)
    end
  end

  local dialog = setmetatable({
    _spec     = spec,
    _leaves   = leaves,
    _focused  = spec.focus,
    _resolved = false,
    _waiters  = {},
  }, Dialog)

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
  }
  for name, fn in pairs(spec.actions or {}) do
    actions[name] = function(event) return call("action " .. name, fn, event) end
  end

  -- Events fire on the window that emits them (no implicit bubbling), so
  -- dialog-wide handlers register on every window.
  for _, win in ipairs(leaves) do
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
    end)
  end

  dialog._host = __smelt_internal.dialog.__open({
    layout = view,
    height = spec.height or "fit",
    min_height = spec.min_height,
    max_height = spec.max_height,
    blocks_agent = spec.blocks_agent or false,
    resizable = spec.resizable ~= false,
  })
  table.insert(dialog_stack, dialog)

  -- Explicit focus override; otherwise the modal host focuses the first
  -- focusable window after mounting the dialog in the root layout.
  if spec.focus then spec.focus:focus() end

  -- The modal owns the dialog's scope, so its keys work in every panel.
  dialog._host:scope(scope, actions)
  views:mount(required[1])

  return dialog
end
