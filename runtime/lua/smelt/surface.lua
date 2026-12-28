-- Where a tool such as /diff or /files shows: a modal overlay over the
-- session, or, launched as `smelt <name>`, the whole terminal. A standalone
-- tool is the only UI, so smelt quits once its overlay closes.
--
-- Tools open where views do (see `chrome.placement`); most take the whole
-- screen. The tool supplies its body and its chrome: `title`, `context`
-- and `hints` (shown on the statusline), each a value or a function read
-- on every paint.

local frame = require("smelt.chrome.frame")
local hints = require("smelt.chrome.hints")
local placement = require("smelt.chrome.placement")

local M = {}
M.__index = M

-- `chrome`: `{ title, context?, hints?, on_title_press? }`. `on_title_press(x)`
-- gets clicks on the title, `x` counted from the title's first cell. A
-- `smelt.chrome.header` supplies its own.
function M.new(name, standalone, chrome)
  local opts = { placement = "page" }
  if not standalone then opts = smelt.ui.presentation(name, opts) end
  return setmetatable({
    standalone = standalone, place = placement.get("view", opts), name = name, chrome = chrome or {}, paints = {},
    owned = {},
  }, M)
end

-- Wrap `body` in the frame of this tool.
function M:frame(body)
  local chrome = self.chrome
  local node, parts = frame.wrap(body, {
    kind = "view", name = self.name, scope = self.scope, on_title_press = chrome.on_title_press,
    title = chrome.title, context = chrome.context,
  }, self.place)
  self.paints = smelt.ui.leaves(parts.header)
  if parts.footer then
    for _, paint in ipairs(smelt.ui.leaves(parts.footer)) do self.paints[#self.paints + 1] = paint end
  end
  return node
end

-- Open the overlay. `opts.layout` is the body; the surface adds the chrome.
function M:overlay(opts)
  local place = self.place
  self.scope = opts.scope
  opts.layout = self:frame(opts.layout)
  self.owned = frame.owned(opts.layout)
  opts.width, opts.height = place.width, place.height
  if not self.standalone and opts.resizable == nil then opts.resizable = place.resizable end
  opts.border, opts.modal, opts.anchor = "none", true, place.anchor
  opts.target, opts.attach = place.target, place.attach
  local on_close, unhint = opts.on_close, nil
  opts.on_close = function()
    frame.release(self.owned)
    self.owned = {}
    if unhint then unhint() end
    if on_close then on_close() end
  end
  self.host = smelt.overlay.new(opts)
  -- The statusline shows the tool's keys while it is open.
  if self.chrome.hints then
    unhint = hints.push(function()
      local shown = self.chrome.hints
      if type(shown) == "function" then return shown() end
      return shown
    end, opts.scope)
  end
  return self.host
end

-- Replace the body, keeping the chrome. Returns false once closed.
function M:set_layout(body)
  local node = self:frame(body)
  local owned = frame.owned(node)
  if not self.host:set_layout(node) then
    frame.release(owned)
    return false
  end
  frame.release(self.owned, owned)
  self.owned = owned
  return true
end

-- Unmount caller-owned windows without closing them. Their owner can
-- mount the same windows elsewhere, retaining selection and viewport.
function M:detach()
  self.host:set_layout(smelt.ui.vbox({}))
  self.host:close()
end

-- Repaint the chrome after its title, context or hints change.
function M:invalidate()
  for _, paint in ipairs(self.paints) do paint:invalidate() end
  if self.chrome.hints then smelt.statusline:invalidate() end
end

-- Estimate only until the first layout. The compositor owns actual geometry.
function M:width()
  local rect = self.host and self.host:rect()
  if rect then return rect.width end
  local width = smelt.terminal.size().width
  local value = self.place.width
  if type(value) == "number" then return math.min(width, value) end
  return math.floor(width * (tonumber(value:match("^(%d+)%%$")) or 100) / 100)
end

function M:height()
  local rect = self.host and self.host:rect()
  if rect then return rect.height end
  local height = smelt.terminal.size().height
  local value = self.place.height
  if type(value) == "number" then return math.min(height, value) end
  return math.floor(height * (tonumber(value:match("^(%d+)%%$")) or 100) / 100)
end

--- Report that the tool cannot run, before it closes. A standalone tool
--- makes smelt exit with code 1 and `reason` as the message; an overlay
--- shows `reason` as an error.
function M:fail(reason)
  if self.standalone then
    smelt.quit({ code = 1, message = reason })
  else
    smelt.notify.error(reason)
  end
end

return M
