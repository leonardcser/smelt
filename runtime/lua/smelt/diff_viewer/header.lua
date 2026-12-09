-- The /diff viewer's header line: view tabs on the left, a caption on the
-- right. The caption shows, in order, a pending question, a timed message,
-- or what the viewer reports. Filling the terminal, the line is a status
-- line; in an overlay it is the frame's top edge.

local MESSAGE_MS = 5000

local Header = {}
Header.__index = Header

-- `o.win`, `o.buf`: the header window and its buffer.
-- `o.standalone`: whether the viewer fills the terminal.
-- `o.tabs`: `{ { name, title }, ... }`; `o.current()` names the shown one.
-- `o.caption()` returns the viewer's caption text and style, or nil.
-- `o.message_prefix()` returns text that leads every message, or nil.
-- `o.divider()` returns the header column of the split divider, or nil.
function Header.new(o)
  return setmetatable({ o = o, tab_ranges = {} }, Header)
end

function Header:close()
  self.closed = true
  if self.message then self.message.timer:remove() end
  self:dismiss()
end

function Header:caption()
  local question = self.question
  if question then return question.text .. "  " .. question.hint, "SmeltAccent" end
  local message = self.message
  if message then return (self.o.message_prefix() or "") .. message.text, message.style end
  return self.o.caption()
end

function Header:render()
  if self.closed then return end
  local o = self.o
  local width = o.win:content_width() or smelt.terminal.size().width or 80
  local tail = o.standalone and " " or "─┐"
  local spans = { { text = o.standalone and "" or "┌", style = "Comment" } }
  local x = o.standalone and 0 or 1
  local compact = width < 44
  local current = o.current()
  self.tab_ranges = {}
  for _, tab in ipairs(o.tabs) do
    local title = tab.title
    if compact and tab.name ~= current then title = title:sub(1, 1) end
    local text = " " .. title .. " "
    spans[#spans + 1] = { text = text, style = tab.name == current
      and { fg = false, bg = "CursorLine", bold = true } or { dim = true } }
    self.tab_ranges[#self.tab_ranges + 1] = { first = x, last = x + #text - 1, name = tab.name }
    x = x + #text
  end
  local text, style = self:caption()
  -- The caption stays right of the divider joint, with a fill cell on
  -- each side of its padding.
  local divider = o.divider()
  local start = math.max(x, divider and divider + 1 or x)
  local room = width - start - smelt.text.width(tail) - 3
  text = text and room > 3 and (" " .. smelt.text.fit(text, room, { pad = false }) .. " ") or ""
  local fill = math.max(0, width - x - smelt.text.width(text) - smelt.text.width(tail))
  local line = {}
  for column = x, x + fill - 1 do
    line[#line + 1] = o.standalone and " " or (column == divider and "┬" or "─")
  end
  spans[#spans + 1] = { text = table.concat(line), style = "Comment" }
  if text ~= "" then spans[#spans + 1] = { text = text, style = style } end
  spans[#spans + 1] = { text = tail, style = "Comment" }
  o.buf:set_lines({ spans })
end

-- The tab at header column `x`, if any.
function Header:tab_at(x)
  for _, range in ipairs(self.tab_ranges) do
    if x >= range.first and x <= range.last then return range.name end
  end
end

-- Show `text` for a few seconds; `kind` is "error" or "info".
function Header:flash(text, kind)
  if self.closed then return end
  if self.message then self.message.timer:remove() end
  local shown = { text = text, style = kind == "error" and "ErrorMsg" or "SmeltAccent" }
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

-- Ask `text` in the header, listing each choice's key. Each window of `wins`
-- takes the choice keys; n, Esc or q cancels.
function Header:ask(text, choices, wins)
  self:dismiss()
  local hints = {}
  local question = { text = text, regs = {} }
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
  for _, choice in ipairs(choices) do hints[#hints + 1] = choice.key .. " " .. choice.label end
  question.hint = table.concat(hints, " · ")
  self:render()
end

return Header
