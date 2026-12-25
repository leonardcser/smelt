-- The frame around a surface: its header rule, the rules and dividers inside
-- its body, and the padding on either side of the body text.
--
--   drawer  ─ title ──────────────────── context ─   docked above the prompt,
--                                                    or a page above the statusline
--   box     ┌─ title ─────────── context ─┐         a floating box
--
-- Edges are gray; a request the turn waits on (`blocks_agent`) carries the
-- accent, because it needs you. An edge the mouse drags lights up.

local glyphs = require("smelt.chrome.glyphs")
local placement = require("smelt.chrome.placement")
local spans = require("smelt.widgets.spans")

local ui = smelt.ui
local M = {}

local EDGE = { fg = "SmeltSeparator" }
local MUTED = { fg = "Comment" }
local TITLE = { fg = false }
local HANDLE = { hl_group = "SmeltResizeHandle" }
-- Rule cells before a drawer's title.
local LEAD = 1

-- The paints the frame made, by handle string. A paint outlives the layouts
-- that show it until removed, so the host of a layout releases them (see
-- `M.release`).
local made = {}

-- A leaf that draws with `draw(slice, ctx)`.
function M.paint(draw, w, h)
  local p = smelt.paint.new(function(slice, ctx) draw(slice, ctx) end)
  made[tostring(p)] = p
  return ui.leaf(p, { size = { w or 1, h or 1 } })
end

-- The frame's paints among the leaves of each node, for `M.release`. Pass
-- the frame `M.wrap` built as well as what a composer made of it, which
-- may leave the frame's own rows out.
function M.owned(...)
  local out = {}
  for i = 1, select("#", ...) do
    for _, leaf in ipairs(ui.leaves((select(i, ...)))) do
      local key = tostring(leaf)
      if made[key] then out[key] = made[key] end
    end
  end
  return out
end

-- Remove the paints of `old` that `new` does not show; both come from
-- `M.owned`. A host calls it when a layout replaces another, and with no
-- `new` once it closes.
function M.release(old, new)
  for key, p in pairs(old or {}) do
    if made[key] == p and not (new and new[key]) then
      made[key] = nil
      p:remove()
    end
  end
end

-- A one-row rule of `glyph` across the leaf.
local function rule(glyph)
  return M.paint(function(slice) slice:fill(0, 0, slice:width(), 1, glyph, EDGE) end)
end

-- The style of an edge drawn as `edge` while it rests. `...` names the sides
-- it belongs to: a corner has two.
local function edge_style(ctx, edge, ...)
  for _, side in ipairs({ ... }) do
    if ctx.resizing and ctx.resizing[side] then return HANDLE end
  end
  return edge
end

-- Lay out `left` and `right` on row `y` of `w` cells, `fill` between them.
-- Reserve the title, then fit the context. Keep the start of long messages.
local function row(slice, y, w, left, right, fill, fill_style)
  local lw, rw = spans.width(left), spans.width(right)
  if lw + rw + 1 > w then
    left = spans.cut(left, w)
    lw = spans.width(left)
    local room = w - lw - 1
    right = room >= 4 and spans.cut(right, room) or {}
    rw = spans.width(right)
  end
  local x = spans.put(slice, 0, y, left)
  local gap = w - lw - rw
  if gap > 0 and fill then slice:fill(x, y, gap, 1, fill, fill_style) end
  spans.put(slice, w - rw, y, right)
end

-- The left side of a header, `left` then the title with one space on each
-- side, and the context. A title may bring its own spaces, as tabs do so the
-- current one's background meets the rule. `shown.x` becomes the title's
-- first cell.
local function header_spans(spec, shown, left, edge)
  local title = spans.of(spec.title, TITLE)
  if #title > 0 then
    if title[1].text:sub(1, 1) ~= " " then left[#left + 1] = { text = " ", style = edge } end
    shown.x = spans.width(left)
    for _, s in ipairs(title) do left[#left + 1] = s end
    if title[#title].text:sub(-1) ~= " " then left[#left + 1] = { text = " ", style = edge } end
  end
  return left, spans.of(spec.context, MUTED)
end

-- ─ title ──────────────── context ─
local function rule_header(spec, shown)
  return M.paint(function(slice, ctx)
    local w = slice:width()
    local edge = edge_style(ctx, spec.blocks_agent and { fg = "SmeltAccent" } or EDGE, "top")
    local left, context = header_spans(spec, shown, { { text = string.rep(glyphs.h, LEAD), style = edge } }, edge)
    local right = {}
    if #context > 0 then
      right[1] = { text = " " }
      for _, s in ipairs(context) do right[#right + 1] = s end
      right[#right + 1] = { text = " " .. string.rep(glyphs.h, LEAD), style = edge }
    end
    row(slice, 0, w, left, right, glyphs.h, edge)
  end)
end

-- ┌─ title ───────── context ─┐
local function box_top(spec, shown)
  return M.paint(function(slice, ctx)
    local w = slice:width()
    local edge = edge_style(ctx, EDGE, "top")
    local corner = { text = "┌", style = edge_style(ctx, EDGE, "top", "left") }
    local left, context = header_spans(spec, shown, { corner, { text = glyphs.h, style = edge } }, edge)
    local right = {}
    if #context > 0 then
      right[1] = { text = " " }
      for _, s in ipairs(context) do right[#right + 1] = s end
      right[#right + 1] = { text = " " .. glyphs.h, style = edge }
    end
    -- The corner stays when the right side drops for room.
    row(slice, 0, w - 1, left, right, glyphs.h, edge)
    slice:set(w - 1, 0, "┐", edge_style(ctx, EDGE, "top", "right"))
  end)
end

local function box_bottom()
  return M.paint(function(slice, ctx)
    local w = slice:width()
    slice:fill(0, 0, w, 1, glyphs.h, edge_style(ctx, EDGE, "bottom"))
    slice:set(0, 0, "└", edge_style(ctx, EDGE, "bottom", "left"))
    slice:set(w - 1, 0, "┘", edge_style(ctx, EDGE, "bottom", "right"))
  end)
end

-- The `side` ("left" or "right") of a box; `tees` maps body rows that hold a
-- full-width rule to the junction drawn there.
local function box_side(side, tees)
  return M.paint(function(slice, ctx)
    local edge = edge_style(ctx, EDGE, side)
    for y = 0, slice:height() - 1 do slice:set(0, y, tees[y] or glyphs.v, edge) end
  end)
end

-- A title row without rules, for a band docked at the top of the screen.
local function band_header(spec, shown)
  return M.paint(function(slice)
    local left, context = header_spans(spec, shown, {})
    local right = {}
    for _, s in ipairs(context) do right[#right + 1] = s end
    if #right > 0 then right[#right + 1] = { text = " " } end
    row(slice, 0, slice:width(), left, right, " ")
  end)
end

-- Cells between a body's edge and its text, on both sides of every surface.
-- A scrollbar paints in the right one.
M.PAD = 1

-- Cells left for body text in a surface of `kind`: the host width less the
-- box sides and the body window's padding.
function M.body_width(kind, spec)
  local w = placement.term()
  local place = placement.get(kind, spec)
  local host = place.width or w
  if type(host) == "string" then
    local pct = tonumber(host:match("^(%d+)%%$"))
    host = pct and math.floor(w * pct / 100) or w
  end
  return math.max(1, math.min(host, w) - (place.box and 2 or 0) - 2 * M.PAD)
end

-- Return the layout and its borrowed parts. Body windows keep their own
-- padding, including those contributed by a source.
function M.wrap(body, spec, place)
  place = place or placement.get(spec.kind, spec)
  local parts = { body = body }
  local middle = body
  local shown = {}
  if place.box then
    local left, right = {}, {}
    for _, y in ipairs(spec.rules or {}) do left[y], right[y] = "├", "┤" end
    middle = ui.hbox({
      { box_side("left", left), width = 1 }, { body, width = "fill" }, { box_side("right", right), width = 1 },
    })
    parts.header, parts.footer = box_top(spec, shown), box_bottom()
  elseif spec.kind == "hud" and place.mode == "slot" then
    parts.header, parts.footer = band_header(spec, shown), rule(glyphs.h)
  else
    parts.header = rule_header(spec, shown)
  end
  if spec.on_title_press then
    local header = ui.leaves(parts.header)[1]
    header:on("release", function(event)
      if event.button == "left" and event.y == 0 and shown.x and event.x >= shown.x then
        spec.on_title_press(event.x - shown.x)
      end
    end)
  end
  -- A host that fits its content measures the body, which still takes the
  -- rows the host gets beyond that.
  local grow = (spec.fit or place.height == "fit") and "grow" or "fill"
  local items = { { parts.header, height = 1 }, { middle, height = grow } }
  if parts.footer then items[3] = { parts.footer, height = "fit" } end
  return ui.vbox(items), parts
end

-- `label ╌╌╌╌╌╌╌ right` in `width` cells: a section inside a body. `right`
-- is text or spans.
function M.section_line(label, width, right)
  local r = right and spans.of(right, MUTED) or {}
  local rw = spans.width(r)
  local rule_w = width - smelt.text.width(label) - 1 - (#r > 0 and rw + 2 or 0)
  local line = {
    { text = label, style = MUTED },
    { text = " " .. string.rep(glyphs.dash, math.max(0, rule_w)) .. (#r > 0 and " " or ""), style = EDGE },
  }
  for _, s in ipairs(r) do line[#line + 1] = s end
  return line
end

-- A one-row section leaf, inset like body text.
function M.section(label)
  return M.paint(function(slice)
    local text = type(label) == "function" and label() or label or ""
    if text == "" then return end
    spans.put(slice, M.PAD, 0, M.section_line(text, math.max(0, slice:width() - 2 * M.PAD)))
  end)
end

-- A dashed rule across the body between a list and its preview, like the
-- rules around an approval's diff. Sections are margins instead and keep
-- the body inset.
function M.divider()
  return rule(glyphs.dash)
end

return M
