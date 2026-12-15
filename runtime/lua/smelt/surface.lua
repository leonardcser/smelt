-- Where a tool such as /diff or /files shows: a modal overlay over the
-- session, or, launched as `smelt <name>`, the whole terminal. A standalone
-- tool is the only UI, so smelt quits once its overlay closes.

local M = {}
M.__index = M

function M.new(name, standalone, defaults)
  local size = standalone and { width = "100%", height = "100%" }
    or smelt.ui.presentation(name, defaults or { width = "85%", height = "75%" })
  return setmetatable({ standalone = standalone, size = size }, M)
end

function M:overlay(opts)
  opts.width, opts.height = self.size.width, self.size.height
  opts.anchor, opts.border, opts.modal = "center", "none", true
  self.host = smelt.overlay.new(opts)
  return self.host
end

-- Estimate only until the first layout. The compositor owns actual geometry.
function M:width()
  local rect = self.host and self.host:rect()
  if rect then return rect.width end
  local width = smelt.terminal.size().width
  local value = self.size.width
  if type(value) == "number" then return math.min(width, value) end
  return math.floor(width * (tonumber(value:match("^(%d+)%%$")) or 100) / 100)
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
