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
  return ui.split("horizontal", opts)
end

-- Whether panes of these minimum widths and the rule between them fit.
function M.fits(width, min_first, min_second)
  return width >= min_first + min_second + 2
end

-- Two panes of a surface: side by side, or only the focused one while the
-- surface is narrow. `compact` tells which.
local Pair = {}
Pair.__index = Pair

-- `key` and `opts` are those of `M.split`, with `min_first` and `min_second`.
function M.pair(surface, key, opts)
  local pair = setmetatable({ surface = surface, opts = opts, split = M.split(key, opts) }, Pair)
  pair:measure()
  return pair
end

-- Read the surface's width again. Returns whether `compact` changed.
function Pair:measure()
  local before = self.compact
  self.compact = not M.fits(self.surface:width(), self.opts.min_first, self.opts.min_second)
  return self.compact ~= before
end

-- The layout of nodes `first` and `second`, of which `focused` has focus.
function Pair:layout(first, second, focused)
  if self.compact then return focused end
  return self.split:layout(first, second)
end

-- Left clicks on the rows of `win`. `press(row)` runs when the button goes
-- down and may return a function to run once it is released on the same row.
-- The returned function tells whether such a click is under way.
function M.clicks(win, press)
  local held
  local function pointer_row(event)
    local rect, scroll = win:rect(), win:scroll()
    if not rect or not scroll then return end
    if event.x < 0 or event.y < 0 or event.x >= rect.width or event.y >= rect.height then return end
    return scroll.top + event.y
  end
  win:on("press", function(event)
    held = nil
    local row = event.button == "left" and pointer_row(event)
    local click = row and press(row)
    if click then held = { row = row, click = click } end
  end)
  win:on("release", function(event)
    local pressed = held
    held = nil
    if pressed and pointer_row(event) == pressed.row then pressed.click() end
  end)
  return function() return held ~= nil end
end

-- Give `win` the inset of a pane body.
function M.body(win)
  win:configure({ pad_left = frame.PAD, pad_right = frame.PAD })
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
    { label and frame.section(label) or M.rule(), height = "fit" },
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

return M
