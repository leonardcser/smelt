-- The chrome of a tool with several views or projects, such as /diff or
-- /files. The view tabs, or a plain title, come first, followed by the shown
-- project when there are several; the context names what the tool shows. A
-- pending question with its keys takes over the title, and a timed message
-- takes over the context. The surface draws all three in the style's header.

local glyphs = require("smelt.chrome.glyphs")
local spans = require("smelt.widgets.spans")
local tabs = require("smelt.chrome.tabs")

local MESSAGE_MS = 5000
-- The title range that names the project.
local PROJECT = {}
local MUTED = { fg = "Comment" }

local Header = {}
Header.__index = Header

-- The header of `surface`, a `smelt.surface`. Create it before the surface
-- opens.
-- `o.title`: the tool's name, or `o.tabs`: `{ { name, title }, ... }`, of which
-- `o.current()` names the shown one and `o.on_tab(name)` shows a clicked one.
-- `o.projects`: the `smelt.widgets.projects` to switch between, if any.
-- `o.caption()` returns the caption text and style, or nil.
-- `o.hints()` returns the hints.
-- `o.message_prefix()` returns text that leads every message, or nil.
function Header.new(surface, o)
  local self = setmetatable({ surface = surface, o = o, ranges = {} }, Header)
  self:attach()
  return self
end

-- Show this header on its surface, from the surface's next layout on. Only a
-- tool that switches between several headers calls it.
function Header:attach()
  self.surface.chrome = {
    title = function() return self:title() end,
    context = function() return self:context() end,
    hints = function() return self:hints() end,
    on_title_press = function(x) self:press(x) end,
  }
end

function Header:close()
  self.closed = true
  if self.message then self.message.timer:remove() end
  self:dismiss()
end

function Header:render()
  if not self.closed then self.surface:invalidate() end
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

-- The title spans: the question, or the title or tabs and the project.
function Header:title()
  local question = self.question
  if question then
    self.ranges = {}
    -- The rule keeps a cell and a space on each side of the title.
    return question_spans(question, self.surface:width() - 4)
  end
  local o = self.o
  local tail = o.projects and o.projects:spans() or {}
  -- The last tab ends in the other cell of the gap.
  if #tail > 0 then table.insert(tail, 1, { text = o.tabs and " " or "  " }) end
  local tail_width = spans.width(tail)
  local parts, ranges, x
  if o.tabs then
    -- The tabs shrink before the context drops.
    local room = self.surface:width() - tail_width - spans.width(self:context() or {}) - 14
    parts, ranges, x = tabs.spans(o.tabs, o.current(), room)
  else
    parts, ranges, x = { { text = o.title } }, {}, smelt.text.width(o.title)
  end
  if tail_width > 0 then ranges[#ranges + 1] = { first = x, last = x + tail_width - 1, name = PROJECT } end
  for _, s in ipairs(tail) do parts[#parts + 1] = s end
  self.ranges = ranges
  return parts
end

-- The context spans: a timed message, or the viewer's caption.
function Header:context()
  if self.question then return nil end
  local message = self.message
  if message then
    local out = {}
    local prefix = self.o.message_prefix and self.o.message_prefix()
    if prefix then out[1] = { text = prefix, style = MUTED } end
    out[#out + 1] = { text = message.mark .. " ", style = message.mark_style }
    out[#out + 1] = { text = message.text, style = { fg = false } }
    return out
  end
  local text, caption_style
  if self.o.caption then text, caption_style = self.o.caption() end
  if not text then return nil end
  return { { text = text, style = { fg = caption_style or "Comment" } } }
end

-- The viewer's hints, or none while a question shows its own keys.
function Header:hints()
  return self.question and {} or self.o.hints()
end

-- A click on title cell `x`: show the tab there, or the next project.
function Header:press(x)
  local name = tabs.at(self.ranges, x)
  if name == PROJECT then self.o.projects:cycle(1) elseif name then self.o.on_tab(name) end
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
