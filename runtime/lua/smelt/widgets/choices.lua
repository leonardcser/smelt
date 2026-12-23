-- Building blocks for sheets, the surfaces where the user makes a decision:
-- a numbered list of choices with digit keys, and the small text rows
-- around it.

local frame = require("smelt.chrome.frame")
local placement = require("smelt.chrome.placement")
local spans = require("smelt.widgets.spans")

local K = {}

local width = smelt.text.width
local cut = spans.cut

local MUTED = { fg = "Comment" }

-- Pad or cut `spans` to exactly `w` cells.
local function fit(row, w)
  local used = spans.width(row)
  if used > w then return cut(row, w) end
  local out = {}
  for i, s in ipairs(row) do out[i] = s end
  if used < w then out[#out + 1] = { text = string.rep(" ", w - used) } end
  return out
end

local function append(dst, src)
  for _, s in ipairs(src) do dst[#dst + 1] = s end
  return dst
end

-- ── Choices ──────────────────────────────────────────────────────────
-- `items`: `{ label, description?, mark?, disabled?, key? }`. `label` and `mark`
-- are strings or spans; `mark` follows the label (a check, a count).
-- Descriptions sit in a muted column beside the labels, or under each
-- label when the row is too narrow. Digits 1-9 pick an item.
--
-- `opts`: `selected` (default 1), `numbered` (default true),
-- `shortcuts` ("submit" default, "select" or false), `wrap` (default true:
-- string labels and descriptions too long for a row continue on the rows
-- below; false cuts them to one row), `on_submit(index, item)` (default:
-- resolve the open dialog with `{ index, item }`), `page(dir)` (return true
-- to handle PageUp or PageDown instead of moving the selection).

-- A window has no rectangle until its first layout.
local function shown(win)
  local rect = win:rect()
  return not rect or (rect.width > 0 and rect.height > 0)
end

-- Scroll one page of the first of `windows` with rows left in `dir`, where 1
-- is down and -1 up. Returns false when none has any.
local function page(windows, dir)
  for i = 1, #windows do
    local win = windows[dir > 0 and i or #windows + 1 - i]
    local scroll = win:scroll()
    if scroll and scroll.overflow then
      local step = math.max(1, scroll.viewport - 1)
      local top = math.max(1, math.min(scroll.max, scroll.top + dir * step))
      if top ~= scroll.top then
        win:set_scroll(top)
        return true
      end
    end
  end
  return false
end

local function resolve_dialog(index, item)
  local dialog = smelt.dialog.current()
  if dialog then dialog:resolve({ index = index, item = item }) end
end

local function multiline(text) return type(text) == "string" and text:find("\n", 1, true) ~= nil end

local function one_line(text)
  return type(text) == "string" and (text:gsub("%s*\n%s*", " ")) or text
end

function K.choices(items, opts)
  opts = opts or {}
  local on_submit = opts.on_submit or resolve_dialog
  local numbered = opts.numbered ~= false
  local wrap = opts.wrap ~= false
  local shortcuts = opts.shortcuts
  if shortcuts == nil then shortcuts = "submit" end

  local buf = smelt.buf.new()
  local win = smelt.win.new(buf, {
    surface = "list", kind = "list", wrap = false,
    hide_cursor = true, pad_left = frame.PAD, pad_right = frame.PAD,
  })

  local self = { _items = {} }
  local selected = 1
  local label_row, item_at = {}, {}
  local rendered_width
  local highlighted = {}
  local keys = {}

  local function enabled(i)
    local it = self._items[i]
    return it ~= nil and not it.disabled
  end

  local function settle(i, dir)
    local n = #self._items
    if n == 0 then return 1 end
    i = math.max(1, math.min(n, i))
    if enabled(i) then return i end
    for step = 1, n do
      local a, b = i + step * dir, i - step * dir
      if a >= 1 and a <= n and enabled(a) then return a end
      if b >= 1 and b <= n and enabled(b) then return b end
    end
    return i
  end

  local function layout(w)
    w = math.max(1, w or 60)
    local n = #self._items
    local numw = numbered and (#tostring(n) + 1) or 0
    local lead = numw > 0 and numw + 1 or 0
    local lw, dw = 0, 0
    local rows_needed = false
    for _, it in ipairs(self._items) do
      rows_needed = rows_needed or wrap and (multiline(it.label) or multiline(it.description))
      local l = spans.width(spans.of(it.label)) + spans.width(spans.of(it.mark))
      if it.mark and it.mark ~= "" then l = l + 1 end
      lw = math.max(lw, l)
      dw = math.max(dw, width(it.description or ""))
    end
    local inline = not rows_needed and (dw == 0 or lead + lw + 2 + dw <= w)

    local lines = {}
    label_row, item_at = {}, {}
    local indent = string.rep(" ", lead)
    local room = math.max(1, w - lead)
    -- `text` in `style` as rows of at most `width` cells: wrapped, or cut
    -- to one row without `wrap`.
    local function rows_of(text, style, width)
      if not wrap then return { cut({ { text = one_line(text), style = style } }, width) } end
      local out = {}
      for k, part in ipairs(smelt.text.wrap_prefixed(text, width)) do out[k] = { { text = part, style = style } } end
      return out
    end
    for i, it in ipairs(self._items) do
      local tone = it.disabled and { fg = "Comment", dim = true } or { fg = false }
      local row = {}
      if numbered then
        append(row, fit({ { text = tostring(i) .. ".", style = MUTED } }, numw))
        row[#row + 1] = { text = " " }
      end
      local mark = it.mark and it.mark ~= "" and spans.of(it.mark, MUTED) or nil
      local label = spans.of(wrap and it.label or one_line(it.label), tone)
      local rows
      if wrap and type(it.label) == "string" and not (inline and dw > 0) then
        rows = rows_of(it.label, tone, math.max(1, room - (mark and spans.width(mark) + 1 or 0)))
        if mark then append(append(rows[#rows], { { text = " " } }), mark) end
        rows[1] = append(row, rows[1])
      else
        if mark then append(append(label, { { text = " " } }), mark) end
        if inline and dw > 0 then
          append(row, fit(label, math.min(lw, room)))
          local desc_room = w - lead - lw - 2
          if desc_room > 0 and it.description and it.description ~= "" then
            row[#row + 1] = { text = "  " }
            append(row, cut({ { text = one_line(it.description), style = MUTED } }, desc_room))
          end
        else
          append(row, cut(label, room))
        end
        rows = { row }
      end
      if not inline and it.description and it.description ~= "" then
        for _, desc in ipairs(rows_of(it.description, MUTED, room)) do rows[#rows + 1] = desc end
      end
      for k, r in ipairs(rows) do
        lines[#lines + 1] = k == 1 and r or append({ { text = indent } }, r)
        item_at[#lines] = i
        if k == 1 then label_row[i] = #lines end
      end
    end
    buf:set_lines(lines)
    rendered_width = w
  end

  -- Put the cursor on the selected item, highlight all its rows, and keep
  -- them in view, also after the window shrinks.
  local function place()
    local row = label_row[selected]
    if not row then
      if highlighted.first then
        highlighted = {}
        win:set_row_highlights({})
      end
      return
    end
    local last = row
    while item_at[last + 1] == selected do last = last + 1 end
    win:reveal(row, { cursor = win:cursor() ~= row, bottom_padding = last - row })
    if row ~= highlighted.first or last ~= highlighted.last then
      highlighted = { first = row, last = last, style = "CursorLine", mode = "always", width = "full" }
      win:set_row_highlights({ highlighted })
    end
  end

  local function select(i, dir)
    selected = settle(i, dir or 1)
    place()
  end

  -- Plugins can move the window cursor too. Read the current row, not the
  -- event's: a queued event may precede a reflow or a newer selection.
  local function sync()
    local i = item_at[win:cursor() or 1]
    if i and i ~= selected then select(i) elseif i then place() end
  end
  win:on("selection_changed", sync)

  win:set_renderer(function()
    sync()
    local w = win:content_width()
    if w and w ~= rendered_width then layout(w) end
    place()
  end)

  local function submit_at(i)
    if not enabled(i) or not shown(win) then return end
    select(i)
    on_submit(i, self._items[i])
  end

  local actions = smelt.list.nav(function(delta)
    sync()
    select(selected + delta, delta < 0 and -1 or 1)
  end)
  actions.first = function() select(1, 1) end
  actions.last = function() select(#self._items, -1) end
  actions.submit = function() self:submit() end
  if opts.page then
    for name, dir in pairs({ page_up = -1, page_down = 1 }) do
      local move = actions[name]
      actions[name] = function() if not opts.page(dir) then move() end end
    end
  end
  win:scope("list", actions)

  local function bind_keys()
    for _, reg in ipairs(keys) do reg:remove() end
    keys = {}
    if not shortcuts then return end
    for i, it in ipairs(self._items) do
      local chord = it.key or (i <= 9 and tostring(i) or nil)
      if chord then
        keys[#keys + 1] = win:key(chord, function()
          if shortcuts == "submit" then submit_at(i) elseif enabled(i) then select(i) end
        end)
      end
    end
  end

  function self:win() return win end
  function self:node()
    self._node = self._node or smelt.ui.leaf(win)
    return self._node
  end
  function self:cursor() sync(); return selected end
  function self:selected() return self._items[self:cursor()] end
  function self:items() return self._items end
  function self:size() return #self._items end
  function self:set_cursor(i) select(i, 1); return self end
  function self:submit() submit_at(self:cursor()) end
  function self:set_items(next_items)
    sync()
    self._items = next_items or {}
    rendered_width = nil
    layout(win:content_width() or (placement.term() - 8))
    bind_keys()
    select(selected, 1)
    return self
  end

  self._items = items or {}
  selected = settle(tonumber(opts.selected or 1) or 1, 1)
  layout(placement.term() - 8)
  bind_keys()
  place()
  return self
end

-- A decision needs both the subject and the answer in view. Page through
-- the subject and any preview before paging the choices themselves.
function K.decision(items, opts)
  local pages = { opts.subject, opts.preview }
  local choices
  choices = K.choices(items, {
    selected = opts.selected,
    page = opts.subject and function(dir) return page(pages, dir) end,
    on_submit = function(i, item)
      if choices:can_submit() then opts.on_submit(i, item) end
    end,
  })
  function choices:can_submit(input)
    return shown(self:win()) and (not opts.subject or shown(opts.subject)) and (not input or shown(input))
  end
  function choices:title(text)
    return function()
      if self:can_submit() then return text end
      return { { text = "terminal too small", style = { fg = "WarningMsg" } } }
    end
  end
  return choices
end

-- A single decision over a subject. More involved flows build the same
-- decision into their own layout and handle submission themselves.
function K.choose(spec)
  return smelt.ui.request(function(ask)
    local subject = smelt.ui.text(spec.subject)
    local choices = K.decision(spec.items, {
      subject = subject,
      on_submit = function(_, item) smelt.dialog.current():resolve(item.action) end,
    })
    return ask({
      name = spec.name, kind = "sheet", title = choices:title(spec.title), context = spec.context,
      hints = { { "enter", "choose" }, { "?", "keys" } },
      focus = choices:win(), min_height = 0, max_height = "fill",
      layout = smelt.ui.vbox({
        { smelt.ui.slot(spec.name, { panels = { { subject } } }), height = "fit" },
        K.spaced(choices:node()),
      }),
    })
  end)
end

-- ── Text rows ────────────────────────────────────────────────────────

-- A read-only text window from styled lines.
function K.text(lines, opts)
  opts = opts or {}
  return smelt.ui.text({ lines = lines, wrap = opts.wrap ~= false })
end

-- One blank row.
function K.gap()
  return frame.paint(function() end, 1, 1)
end

-- `node` under a blank row, as a sheet row. The blank goes first when the
-- sheet runs out of room.
function K.spaced(node)
  return { smelt.ui.vbox({ { K.gap(), height = "max:1" }, { node, height = "fit" } }), height = "fit" }
end

K.MUTED = MUTED

return K
