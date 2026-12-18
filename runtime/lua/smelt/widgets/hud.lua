-- Shared pieces of the live surfaces (inspector, which-key) and the key
-- help: label/value rows and section rows inside a text body, a column
-- layout that drops detail rows when room runs out, and a host that mounts
-- a live text body where HUDs open.

local frame = require("smelt.chrome.frame")
local hints = require("smelt.chrome.hints")
local placement = require("smelt.chrome.placement")
local spans = require("smelt.widgets.spans")

local ui = smelt.ui
local M = {}

local width = smelt.text.width
local GAP = 3

local function pad(row, w)
  local used = spans.width(row)
  if used < w then row[#row + 1] = { text = string.rep(" ", w - used) } end
  return row
end

-- `text` with its first letter lowercased, unless it starts an acronym.
function M.lower_first(text)
  text = tostring(text or "")
  if text:match("^%u%u") then return text end
  return (text:gsub("^%u", string.lower))
end

-- A section row in a text body, drawn like `frame.section`.
function M.section(label, w)
  return frame.section_line(label, w)
end

-- A muted label column and the value, cut to `w`.
function M.kv(label, value, label_w, w)
  local out = { { text = label .. string.rep(" ", math.max(0, label_w - width(label))), style = { fg = "Comment" } } }
  for _, s in ipairs(spans.cut(spans.of(value), math.max(0, w - label_w))) do out[#out + 1] = s end
  return out
end

-- Rows of `block` up to priority `cutoff`. A row is `{ label, value, prio? }`
-- or `{ label?, spans = fn(width, label_width), prio? }`.
local function visible_rows(block, cutoff)
  local out = {}
  for _, row in ipairs(block.rows) do
    if (row.prio or 1) <= cutoff then out[#out + 1] = row end
  end
  return out
end

local function block_height(block, cutoff)
  local n = #visible_rows(block, cutoff)
  if n == 0 then return 0 end
  return n + ((block.title or block.header) and 1 or 0)
end

local function render_block(block, cutoff, w, label_w, lines)
  local rows = visible_rows(block, cutoff)
  if #rows == 0 then return end
  if block.header then lines[#lines + 1] = spans.cut(block.header(w), w)
  elseif block.title then lines[#lines + 1] = M.section(block.title, w) end
  for _, row in ipairs(rows) do
    if row.spans then lines[#lines + 1] = spans.cut(row.spans(w, label_w), w)
    else lines[#lines + 1] = M.kv(row[1], row[2], label_w, w) end
  end
end

-- Split `heights` into `n` contiguous groups with the smallest tallest group.
local function partition(heights, n)
  local best, best_h
  local function walk(start, left, groups, tallest)
    if left == 1 then
      local h = 0
      for i = start, #heights do h = h + heights[i] end
      local all = { table.unpack(groups) }
      all[#all + 1] = { start, #heights }
      tallest = math.max(tallest, h)
      if not best_h or tallest < best_h then best, best_h = all, tallest end
      return
    end
    local h = 0
    for stop = start, #heights - left + 1 do
      h = h + heights[stop]
      local next_groups = { table.unpack(groups) }
      next_groups[#next_groups + 1] = { start, stop }
      walk(stop + 1, left - 1, next_groups, math.max(tallest, h))
    end
  end
  walk(1, n, {}, 0)
  return best, best_h
end

-- Lay `blocks` out in `w` cells: side by side in columns at least `min_col`
-- wide, each block under its section row. With `max_rows`, detail rows
-- (priority 3, then 2) drop until everything fits; what still does not fit
-- is cut. Returns the lines as span lists.
function M.layout(blocks, w, max_rows, opts)
  opts = opts or {}
  local min_col = opts.min_col or 34
  local shown = {}
  for _, b in ipairs(blocks) do if #b.rows > 0 then shown[#shown + 1] = b end end
  if #shown == 0 then return {} end
  local ncols = math.max(1, math.min(#shown, (w + GAP) // (min_col + GAP)))
  local cutoff, groups = 3, nil
  for c = 3, 1, -1 do
    cutoff = c
    local heights = {}
    for i, b in ipairs(shown) do heights[i] = block_height(b, c) end
    local tallest
    groups, tallest = partition(heights, ncols)
    if not max_rows or tallest <= max_rows then break end
  end
  -- Columns whose blocks all prefer a width keep it; the others share the rest.
  local even = (w - GAP * (ncols - 1)) // ncols
  local widths, fixed, flexible = {}, 0, 0
  for i, group in ipairs(groups) do
    local pref = 0
    for b = group[1], group[2] do
      if not shown[b].w then pref = nil break end
      pref = math.max(pref, shown[b].w)
    end
    if pref and pref < even and ncols > 1 then widths[i] = pref; fixed = fixed + pref else flexible = flexible + 1 end
  end
  local remaining = w - GAP * (ncols - 1) - fixed
  for i = 1, #groups do
    if not widths[i] then
      widths[i] = remaining // flexible
      remaining, flexible = remaining - widths[i], flexible - 1
    end
  end
  local columns = {}
  for i, group in ipairs(groups) do
    local col_w = widths[i]
    local lines = {}
    local label_w = opts.label_w or 0
    if not opts.label_w then
      for b = group[1], group[2] do
        for _, row in ipairs(visible_rows(shown[b], cutoff)) do
          if row[1] then label_w = math.max(label_w, width(row[1]) + 2) end
        end
      end
    end
    for b = group[1], group[2] do render_block(shown[b], cutoff, col_w, label_w, lines) end
    columns[i] = lines
  end
  local height = 0
  for _, lines in ipairs(columns) do height = math.max(height, #lines) end
  if max_rows then height = math.min(height, max_rows) end
  local out = {}
  for y = 1, height do
    local line = {}
    for i, lines in ipairs(columns) do
      local cell = lines[y] or {}
      if i < #columns then cell = pad({ table.unpack(cell) }, widths[i]) end
      for _, s in ipairs(cell) do line[#line + 1] = s end
      if i < #columns then line[#line + 1] = { text = string.rep(" ", GAP) } end
    end
    out[y] = line
  end
  return out
end

-- ── Live host ────────────────────────────────────────────────────────
-- Mounts a text body in a screen slot or floating overlay.

-- Room for the body as `width, rows`: the placement less the frame drawn
-- around `node` (measured with a one-row body). Bands take at most 40% of
-- the screen, boxes 75%.
local function budget(place, node)
  local tw, th = placement.term()
  local w = type(place.width) == "number" and place.width or tw
  local rows
  if not place.box then rows = th * 2 // 5
  elseif type(place.height) == "number" then rows = place.height
  else rows = th * 3 // 4 end
  local nw, nh = ui.measure(node, w, th)
  local chrome_rows = math.max(0, nh - 1)
  local sides = place.box and 2 or 0
  return math.max(8, w - sides - 2 * frame.PAD), math.max(3, rows - chrome_rows)
end

-- `spec`: name, title, context (fn), lines(width, max_rows) -> span lines,
-- interval (ms) for live content, place (fn returning a placement, default
-- the HUD placement), kind (the frame, default `hud`) and on_title_press
-- (see `frame.wrap`). With `scope` and `actions`, a keymap scope, the body
-- takes focus on a click or `host:focus()`, and `hints` show while it has it.
function M.host(spec)
  local host = {}
  local state = {}
  local kind = spec.kind or "hud"

  local function render()
    if not state.width then return end
    local w, rows = state.width, state.rows
    local cw = state.win and state.win:content_width()
    if cw and cw > 0 then w = cw end
    -- A box the user made taller has room for more.
    local rect = state.win and state.win:rect()
    if rect then rows = math.max(rows, rect.height) end
    local ok, lines = pcall(spec.lines, w, rows)
    if not ok then lines = { { { text = tostring(lines), style = { fg = "ErrorMsg" } } } } end
    if #lines == 0 then lines = { "" } end
    state.buf:set_lines(lines)
  end

  function host:is_open() return state.buf ~= nil end

  -- Cells across the body, or nil before it is laid out.
  function host:width()
    local rect = state.win and state.win:rect()
    return rect and rect.width
  end

  function host:focus()
    if state.win then state.win:focus() else state.focus = true end
  end

  local function unhint()
    if state.unhint then state.unhint() end
    state.unhint = nil
  end

  -- Content can change outside a frame (a key still pending), so ask for one.
  function host:refresh()
    render()
    ui.invalidate()
  end

  function host:close()
    if state.timer then state.timer:remove() end
    unhint()
    if state.overlay then state.overlay:close() end
    if state.reg then state.reg:remove() end
    frame.release(state.chrome)
    state = {}
  end

  function host:open()
    if state.buf then return render() end
    local place = spec.place and spec.place() or placement.get("hud")
    state.buf = smelt.buf.new({ readonly = true })
    state.buf:set_lines({ "" })
    local frame_spec = { name = spec.name, kind = kind, title = spec.title, context = spec.context, fit = true,
      on_title_press = spec.on_title_press }
    -- Slots own the windows their factory creates, so build the view there.
    local function view()
      local focus = state.focus or (state.win and state.win:focused())
      state.focus = nil
      local win = smelt.ui.text({ buf = state.buf, wrap = false, interactive = spec.scope ~= nil,
        pad_left = frame.PAD, pad_right = frame.PAD })
      win:configure({ scrollbar = false, hide_cursor = true })
      if spec.scope then
        win:scope(spec.scope, spec.actions)
        win:on("focus", function()
          unhint()
          state.unhint = hints.push(spec.hints, spec.scope)
        end)
        win:on("blur", unhint)
      end
      win:on("resized", render)
      local node = frame.wrap(ui.leaf(win), frame_spec, place)
      -- A slot builds the view again on each mount; drop the last chrome.
      local chrome = frame.owned(node)
      frame.release(state.chrome, chrome)
      state.chrome = chrome
      state.win = win
      if focus then win:focus() end
      state.width, state.rows = budget(place, node)
      render()
      return node
    end
    if place.mode == "overlay" then
      state.overlay = smelt.overlay.new({
        layout = view(), modal = false, blocks_agent = false, border = "none",
        draggable = place.draggable, resizable = place.resizable,
        anchor = place.anchor, target = place.target, attach = place.attach,
        corner = place.corner, row = place.row, col = place.col,
        width = place.width, height = place.height,
      })
    else
      state.reg = ui.source(place.slot or "screen.top", spec.name, view, { height = "fit" })
    end
    if spec.interval then state.timer = smelt.timer.every(spec.interval, render) end
  end

  return host
end

return M
