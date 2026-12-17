-- Rows for read-only bodies: a body window whose rows rebuild at its width,
-- label/value rows, sections, meters and tables. Rows are span lists for
-- `buf:set_lines`.

local frame = require("smelt.chrome.frame")
local glyphs = require("smelt.chrome.glyphs")
local placement = require("smelt.chrome.placement")
local spans = require("smelt.widgets.spans")

local M = {}

local MUTED = { fg = "Comment" }
M.MUTED = MUTED
-- The default width of a label column.
M.LABEL = 12

local width_of = function(text) return smelt.text.width(text or "") end

local function pad(n) return string.rep(" ", math.max(0, n)) end

-- `smelt.text.fit` with an ellipsis.
function M.fit(text, w, opts)
  local o = { suffix = glyphs.ell }
  for k, v in pairs(opts or {}) do o[k] = v end
  return smelt.text.fit(text, w, o)
end

-- A blank row.
function M.blank() return { { text = "" } } end

-- One muted sentence, as an empty state inside a body.
function M.note(text, style) return { { text = text, style = style or MUTED } } end

-- One muted line for an empty list, plus an optional next step.
function M.empty(text, next_step)
  local lines = { { { text = text, style = MUTED } } }
  if next_step then lines[#lines + 1] = { { text = next_step, style = { fg = "Comment", dim = true } } } end
  return lines
end

-- `label ╌╌╌╌╌╌` across the body.
function M.section(label, width, right)
  return frame.section_line(label, width, right)
end

-- Label/value rows. `value` is a string (wrapped under the value column) or
-- spans (one row). Options: `label_w`, `style` (value), `cut = "left"` for
-- paths (one row, cut from the left) or `"right"` (one row), `right` (spans
-- or text pushed to the right edge, muted by default).
function M.kv(width, label, value, opts)
  opts = opts or {}
  local lw = opts.label_w or M.LABEL
  local head = { text = M.fit(label, lw) .. "  ", style = MUTED }
  local room = math.max(1, width - lw - 2)
  local right = opts.right and spans.of(opts.right, MUTED) or nil
  if type(value) == "table" then
    local line = { head }
    for _, s in ipairs(spans.of(value)) do line[#line + 1] = s end
    if right then
      local used = lw + 2 + spans.width(spans.of(value))
      local rw = spans.width(right)
      if used + 2 + rw <= width then
        line[#line + 1] = { text = pad(width - used - rw) }
        for _, s in ipairs(right) do line[#line + 1] = s end
      end
    end
    return { line }
  end
  value = tostring(value or "")
  if opts.cut == "right" then
    return { { head, { text = M.fit(value, room, { pad = false }), style = opts.style } } }
  end
  if opts.cut == "left" then
    local text = value
    if width_of(text) > room then text = glyphs.ell .. spans.tail(text, room - width_of(glyphs.ell)) end
    return { { head, { text = text, style = opts.style } } }
  end
  local rw = right and spans.width(right) or 0
  local first_room = right and room - rw - 2 or room
  local rows = smelt.text.wrap_prefixed(value, math.max(1, first_room), { prefix = "", cont_prefix = "" })
  if right and #rows > 1 then rows = smelt.text.wrap_prefixed(value, room, { prefix = "", cont_prefix = "" }) end
  local out = {}
  for i, text in ipairs(rows) do
    local line = { i == 1 and head or { text = pad(lw + 2) }, { text = text, style = opts.style } }
    if i == 1 and right and (#rows == 1) then
      line[#line + 1] = { text = pad(width - lw - 2 - width_of(text) - rw) }
      for _, s in ipairs(right) do line[#line + 1] = s end
    end
    out[#out + 1] = line
  end
  if #out == 0 then out[1] = { head } end
  return out
end

-- A meter of `w` cells: full blocks, then shade. The fill turns to a
-- warning near the limit and an error at it unless `opts.fill` sets it.
-- `opts.tick` (0..1) marks a point on the empty part, such as the time
-- passed in a usage window.
function M.meter(ratio, w, opts)
  opts = opts or {}
  ratio = math.max(0, math.min(1, tonumber(ratio) or 0))
  w = math.max(0, w)
  local full = math.floor(ratio * w + 0.5)
  if ratio > 0 and full == 0 and w > 0 then full = 1 end
  local fill = opts.fill
  if not fill then
    if ratio >= 0.95 then fill = { fg = "ErrorMsg" }
    elseif ratio >= 0.8 then fill = { fg = "WarningMsg" }
    else fill = { fg = false } end
  end
  local out = { { text = string.rep(glyphs.block, full), style = fill } }
  local rest = { fg = "SmeltSeparator" }
  local tick = opts.tick and math.min(w - 1, math.floor(opts.tick * w + 0.5))
  if tick and tick >= full then
    out[#out + 1] = { text = string.rep(glyphs.shade, tick - full), style = rest }
    out[#out + 1] = { text = glyphs.v, style = MUTED }
    out[#out + 1] = { text = string.rep(glyphs.shade, w - tick - 1), style = rest }
  else
    out[#out + 1] = { text = string.rep(glyphs.shade, w - full), style = rest }
  end
  return out
end

-- One table row through `spans.cells`.
M.cells = spans.cells

-- Append `rows` (a list of lines) to `lines`.
function M.add(lines, rows)
  for _, row in ipairs(rows) do lines[#lines + 1] = row end
  return lines
end

-- A read-only body window whose rows `build(width)` rebuilds whenever its
-- content width changes. Returns the window and a refresh function.
function M.body(build, opts)
  opts = opts or {}
  local buf = smelt.buf.new({ readonly = true })
  local win = smelt.ui.text({
    buf = buf, interactive = opts.interactive ~= false, wrap = false, pad_left = opts.pad_left or frame.pad("view"),
  })
  win:configure({ hide_cursor = true })
  local function render()
    local w = win:content_width() or math.max(20, placement.term() - 6)
    buf:set_lines(build(w))
  end
  win:set_renderer(render)
  render()
  return win, render
end

-- A named viewer whose panels share the selection, not each other's windows.
-- Each open owns its cursor, including while a screen slot remounts a panel.
function M.browser(name)
  local ui = smelt.ui
  ui.declare(name, { host = "viewer", panels = { "entries", "preview" } })
  local footer = ui.declare(name .. ".footer")
  return function(opts)
    local subscribe, publish = ui.selection()
    local cursor, selected = opts.cursor, nil
    local empty = #opts.items == 0
    local function entries()
      if empty then return (M.body(function() return M.empty(table.unpack(opts.empty)) end)) end
      local list = smelt.list.new({
        items = opts.items, hide_cursor = true, pad_left = frame.pad("view"),
        render = function(item, width) return { spans = opts.render(item, width or 60) } end,
      })
      if cursor then list:set_cursor(cursor) end
      local function update()
        cursor, selected = list:cursor(), list:selected()
        publish(selected)
      end
      list:win():on("cursor_moved", update)
      update()
      return list:win()
    end
    local function preview(ctx)
      if empty or not opts.preview then return end
      local item
      local win, refresh = M.body(function(width)
        return item and opts.preview(item, width) or {}
      end, { interactive = false })
      ctx.on_select(function(value) item = value; refresh() end)
      return ui.vbox({ { frame.divider(), height = 1 }, { ui.leaf(win), height = "fill" } })
    end
    local picked = ui.show({
      name = name, kind = "list", placement = "page", title = opts.title, context = opts.context,
      scope = opts.scope or "dialog.view", actions = opts.actions, data = opts.items, on_select = subscribe,
      hints = empty and { { "f1", "keys" } } or opts.hints,
      panels = {
        { entries, name = "entries", height = empty and "fill" or "fit" },
        { preview, name = "preview", height = "fill" },
        { ui.slot(footer, { data = opts.items, on_select = subscribe }), height = "fit" },
      },
      on_submit = function(dialog) if selected then dialog:resolve(selected) end end,
    }):wait()
    return picked, cursor
  end
end

-- Compact age of a past time: `now`, `4m`, `2h`, `3d`.
function M.ago(at_ms)
  if not at_ms then return "" end
  local secs = math.max(0, smelt.time.now_ms() - at_ms) // 1000
  if secs < 60 then return "now" end
  if secs < 3600 then return (secs // 60) .. "m" end
  if secs < 86400 then return (secs // 3600) .. "h" end
  return (secs // 86400) .. "d"
end

-- Short time for a reset or an expiry: `17:00` today, `Sat 09:00` this
-- week, `Jan 09` later.
function M.when(at_ms)
  if not at_ms then return nil end
  local now = smelt.time.now_ms()
  local today = smelt.time.format("%Y-%m-%d", { at = now })
  if smelt.time.format("%Y-%m-%d", { at = at_ms }) == today then
    return smelt.time.format("%H:%M", { at = at_ms })
  end
  if at_ms > now and at_ms - now < 6 * 86400000 then
    return smelt.time.format("%a %H:%M", { at = at_ms })
  end
  return smelt.time.format("%b %d", { at = at_ms })
end

return M
