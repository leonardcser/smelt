-- F12 shows live frame times and ranks scopes by total time. Collection runs while the tab shows,
-- unless something else (such as `--bench`) already turned it on.

local inspector = require("smelt.inspector")
local kit = require("smelt.widgets.hud")
local rows = require("smelt.widgets.rows")
local spans = require("smelt.widgets.spans")

local MUTED = { fg = "Comment" }
local FRAME = "app:tick_compositor"

local owns_perf = false

-- Milliseconds with three significant digits.
local function ms(us)
  local v = (us or 0) / 1000
  if v < 10 then return string.format("%.2f", v) end
  if v < 100 then return string.format("%.1f", v) end
  return string.format("%d", math.floor(v + 0.5))
end

-- Over a frame at 60 Hz is an error, over half of one a warning, under a
-- millisecond noise.
local function level(us)
  if us >= 16000 then return { fg = "ErrorMsg" } end
  if us >= 8000 then return { fg = "WarningMsg" } end
  if us < 1000 then return MUTED end
  return nil
end

-- `compositor:lua_renderers` reads as area `compositor`, name `lua renderers`.
local function names(label)
  local area, name = label:match("^([^:]+):(.+)$")
  if not area then return "", (label:gsub("_", " ")) end
  return (area:gsub("_", " ")), (name:gsub("[_:]", " "))
end

-- Area and scope name, then last, p99 and call count. The area drops on
-- narrow rows, the call count on the narrowest.
local function columns(width, area_w)
  return {
    area = width >= 52 and area_w or nil,
    calls = width >= 34,
  }
end

local function row_cells(width, area_w, area, name, r)
  local c = columns(width, area_w)
  return spans.cells(width, {
    { text = area, w = c.area, min = c.area and 0 or width + 1, style = MUTED },
    { text = name, flex = true },
    { text = ms(r.last_us), w = 7, align = "right", style = level(r.last_us) },
    { text = ms(r.p99_us), w = 7, align = "right", style = level(r.p99_us) },
    { text = tostring(math.min(r.count or 0, 99999)), w = 5, align = "right", min = c.calls and 0 or width + 1, style = MUTED },
  })
end

-- The section row carries the column headings.
local function header(width)
  local c = columns(width, 0)
  local right = spans.cells(28, {
    { text = "last ms", w = 7, align = "right" },
    { text = "p99 ms", w = 7, align = "right" },
    { text = "calls", w = 5, align = "right", min = c.calls and 0 or 99 },
  })
  for _, s in ipairs(right) do s.style = MUTED end
  local right_w = spans.width(right)
  local out = kit.section("scopes", width - right_w - 1)
  out[#out + 1] = { text = string.rep(" ", math.max(1, width - spans.width(out) - right_w)) }
  for _, s in ipairs(right) do out[#out + 1] = s end
  return out
end

local function scope_block(samples)
  local area_w = 0
  local named = {}
  for i, r in ipairs(samples) do
    local area, name = names(r.label)
    area_w = math.min(12, math.max(area_w, smelt.text.width(area)))
    named[i] = { area = area, name = name, r = r }
  end
  local out = {}
  for i, n in ipairs(named) do
    out[i] = { prio = i <= 5 and 1 or (i <= 9 and 2 or 3), spans = function(w)
      return row_cells(w, area_w, n.area, n.name, n.r)
    end }
  end
  return { header = header, rows = out }
end

local function frame_rows(r)
  local value = function(us) return { { text = ms(us), style = level(us) }, { text = " ms", style = MUTED } } end
  return {
    { "last", value(r.last_us) },
    { "median", value(r.p50_us or r.last_us) },
    { "p99", value(r.p99_us) },
    { "worst", value(r.max_us or r.p99_us), prio = 2 },
    { "frames", tostring(r.count or 0) },
  }
end

local function lines(width, max_rows)
  local snap = smelt.perf.snapshot(24) or {}
  local frame, scopes = nil, {}
  for _, r in ipairs(snap.durations or {}) do
    if r.label == FRAME then frame = r else scopes[#scopes + 1] = r end
  end
  if not frame and #scopes == 0 then return rows.empty("no samples yet") end
  local blocks = {}
  if frame then blocks[#blocks + 1] = { title = "frame", rows = frame_rows(frame), w = 26 } end
  if #scopes > 0 then blocks[#blocks + 1] = scope_block(scopes) end
  return kit.layout(blocks, width, max_rows, { min_col = 30 })
end

inspector.tab({
  id = "timing",
  label = "timing",
  lines = lines,
  on_show = function()
    owns_perf = not smelt.perf.enabled()
    if owns_perf then
      smelt.perf.clear()
      smelt.perf.set_enabled(true)
    end
    smelt.statusline:invalidate()
  end,
  on_hide = function()
    if owns_perf then
      smelt.perf.set_enabled(false)
      smelt.perf.clear()
      owns_perf = false
    end
    smelt.statusline:invalidate()
  end,
})

smelt.keymap.set("", "<F12>", function() inspector.toggle("timing") end, { desc = "Inspect frame timing" })
