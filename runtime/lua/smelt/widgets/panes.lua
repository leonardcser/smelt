-- Pieces the full-screen tools share (/diff, /files, /search, /resume,
-- /subagents): split panes, the rules between stacked panes, the filter
-- row, and key labels for their hints.

local frame = require("smelt.chrome.frame")
local glyphs = require("smelt.chrome.glyphs")

local ui = smelt.ui
local M = {}

local EDGE = { fg = "SmeltSeparator" }

-- A side-by-side split remembered under `key`.
function M.split(key, opts)
  opts = opts or {}
  opts.key = key
  opts.divider = { normal = EDGE }
  return ui.split("horizontal", opts)
end

-- Give `win` the inset of a pane body.
function M.body(win)
  local pad = frame.pad("view")
  win:configure({ pad_left = pad, pad_right = pad })
end

-- A rule between stacked panes.
function M.rule()
  return frame.paint(function(slice) slice:fill(0, 0, slice:width(), 1, glyphs.h, EDGE) end, 1, 1)
end

-- A bottom input with an optional count or heading. On short screens
-- the rules give way before the editable row.
function M.filter(input, count, label)
  local row = ui.leaf(input)
  if count then row = ui.hbox({ { row, width = "fill" }, { count, width = "fit" } }) end
  return ui.vbox({
    { label and frame.section(label, "view") or M.rule(), height = "fit" },
    { row, height = 1 },
    { M.rule(), height = "max:1" },
  })
end

-- The keys help hint of a tool focused on an input or a text pane, where
-- `?` types or searches backward.
M.KEYS = { "f1", "keys" }

-- A short duration: `42s`, `7m`, `3h 05m`.
function M.duration(ms)
  local secs = math.max(0, tonumber(ms) or 0) // 1000
  if secs < 60 then return secs .. "s" end
  if secs < 3600 then return (secs // 60) .. "m" end
  return string.format("%dh %02dm", secs // 3600, (secs % 3600) // 60)
end

-- How long ago `ts_ms` was: `42s`, `7m`, `3h`, `2d`.
function M.ago(ts_ms, now_ms)
  if not ts_ms or ts_ms <= 0 then return "" end
  local secs = math.max(0, (now_ms - ts_ms) // 1000)
  if secs < 60 then return secs .. "s" end
  if secs < 3600 then return (secs // 60) .. "m" end
  if secs < 86400 then return (secs // 3600) .. "h" end
  return (secs // 86400) .. "d"
end

return M
