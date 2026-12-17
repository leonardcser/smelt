-- The /diff viewer's chrome. The view tabs are the title, followed by the
-- shown project when the session spans several; the context names what the
-- viewer shows. A pending question with its keys takes over the title, and a
-- timed message takes over the context. The surface draws all three in
-- the style's header.

local glyphs = require("smelt.chrome.glyphs")
local spans = require("smelt.widgets.spans")

local MESSAGE_MS = 5000
local MUTED = { fg = "Comment" }

local Header = {}
Header.__index = Header

-- `o.tabs`: `{ { name, title }, ... }`; `o.current()` names the shown one.
-- `o.project()` returns the shown project's label, position and count when
-- there are several, else nil.
-- `o.caption()` returns the viewer's caption text and style, or nil.
-- `o.hints()` returns the viewer's hints.
-- `o.message_prefix()` returns text that leads every message, or nil.
-- `o.width()` returns the header width.
-- `o.changed()` repaints the chrome.
function Header.new(o)
  return setmetatable({ o = o, ranges = {} }, Header)
end

function Header:close()
  self.closed = true
  if self.message then self.message.timer:remove() end
  self:dismiss()
end

function Header:render()
  if not self.closed then self.o.changed() end
end

-- The tabs as pills, the shown one raised, cut to `room` cells: other tabs
-- shrink to their first letter, then drop.
local CURRENT = { bg = "SmeltRaisedBg", bold = true }

local function tab_spans(o, room)
  local current = o.current()
  for _, mode in ipairs({ "full", "letters", "current" }) do
    local parts, ranges, x = {}, {}, 0
    for _, tab in ipairs(o.tabs) do
      local is_current = tab.name == current
      if mode ~= "current" or is_current then
        local label = (mode == "letters" and not is_current) and tab.title:sub(1, 1) or tab.title
        local text = " " .. label .. " "
        parts[#parts + 1] = { text = text, style = is_current and CURRENT or MUTED }
        ranges[#ranges + 1] = { first = x, last = x + #text - 1, name = tab.name }
        x = x + #text
      end
    end
    if x <= room or mode == "current" then return parts, ranges, x end
  end
end

-- The question and the keys that answer it. A choice without a label answers
-- as the question reads: `discard changes? y/n`. The question is cut before
-- its keys.
local KEY = { fg = false, bold = true }

local function question_spans(question, room)
  local keys = {}
  if #question.choices == 1 and not question.choices[1].label then
    keys = { { text = " " .. question.choices[1].key .. "/n", style = KEY } }
  else
    for _, choice in ipairs(question.choices) do
      keys[#keys + 1] = { text = "  " .. choice.key, style = KEY }
      keys[#keys + 1] = { text = " " .. choice.label, style = MUTED }
    end
    keys[#keys + 1] = { text = "  n", style = KEY }
    keys[#keys + 1] = { text = " cancel", style = MUTED }
  end
  local text = { { text = question.text, style = { fg = "SmeltAccent", bold = true } } }
  local out = spans.cut(text, room - spans.width(keys))
  for _, key in ipairs(keys) do out[#out + 1] = key end
  return out
end

-- The title spans: the question, or the tabs and the project.
function Header:title()
  local question = self.question
  if question then
    self.ranges = {}
    -- The rule keeps a cell and a space on each side of the title.
    return question_spans(question, (self.o.width() or 80) - 4)
  end
  local o = self.o
  local project = o.project()
  local tail = {}
  if project then
    tail = {
      { text = "  " .. glyphs.sep .. "  ", style = MUTED },
      { text = project.label, style = { fg = false } },
      { text = " " .. project.index .. "/" .. project.count, style = MUTED },
    }
  end
  local tail_width = spans.width(tail)
  -- The tabs shrink before the context drops.
  local right = self:context() or {}
  local room = (o.width() or 80) - tail_width - spans.width(right) - 14
  local parts, ranges, x = tab_spans(o, room)
  if project then
    ranges[#ranges + 1] = { first = x, last = x + tail_width - 1, name = "project" }
    for _, s in ipairs(tail) do parts[#parts + 1] = s end
  end
  self.ranges = ranges
  return parts
end

-- The context spans: a timed message, or the viewer's caption.
function Header:context()
  if self.question then return nil end
  local message = self.message
  if message then
    local out = {}
    local prefix = self.o.message_prefix()
    if prefix then out[1] = { text = prefix, style = MUTED } end
    out[#out + 1] = { text = message.mark .. " ", style = message.mark_style }
    out[#out + 1] = { text = message.text, style = { fg = false } }
    return out
  end
  local text, caption_style = self.o.caption()
  if not text then return nil end
  return { { text = text, style = { fg = caption_style or "Comment" } } }
end

-- The viewer's hints, or none while a question shows its own keys.
function Header:hints()
  return self.question and {} or self.o.hints()
end

-- What title cell `x` shows: a tab name, "project", or nil.
function Header:tab_at(x)
  for _, range in ipairs(self.ranges) do
    if x >= range.first and x <= range.last then return range.name end
  end
end

-- Show `text` after its kind's mark for a few seconds; `kind` is "error" or
-- "success".
function Header:flash(text, kind)
  if self.closed then return end
  if self.message then self.message.timer:remove() end
  local shown = kind == "error" and { text = text, mark = glyphs.err, mark_style = { fg = "ErrorMsg" } }
    or { text = text, mark = glyphs.ok, mark_style = { fg = "SmeltSuccess" } }
  self.message = shown
  shown.timer = smelt.timer.after(MESSAGE_MS, function()
    if self.message == shown then
      self.message = nil
      self:render()
    end
  end)
  self:render()
end

function Header:asking()
  return self.question ~= nil
end

function Header:dismiss()
  local question = self.question
  if not question then return end
  self.question = nil
  for _, reg in ipairs(question.regs) do reg:remove() end
  self:render()
end

-- Ask `text` in the title, followed by the keys of `choices`, each
-- `{ key, label?, run }`. Each window of `wins` takes the choice keys; n, Esc
-- or q cancels.
function Header:ask(text, choices, wins)
  self:dismiss()
  local question = { text = text, choices = choices, regs = {} }
  self.question = question
  for _, win in ipairs(wins) do
    for _, choice in ipairs(choices) do
      question.regs[#question.regs + 1] = win:key(choice.key, function()
        self:dismiss()
        choice.run()
      end)
    end
    for _, key in ipairs({ "n", "esc", "q" }) do
      question.regs[#question.regs + 1] = win:key(key, function() self:dismiss() end)
    end
  end
  self:render()
end

return Header
