-- A window that shows a session's transcript. A newly shown session leaves
-- the window blank while it loads, and says so only once the load is slow,
-- so fast loads never flash a message.

-- A load says so only once it takes this long.
local LOADING_DELAY_MS = 150

---@class smelt.SessionPreview
---@field private buf smelt.buf.Buf
---@field private win smelt.win.Win
---@field private key? string The session the window shows or loads.
---@field private args? table The last `smelt.session.render_preview_into` options.
---@field private timer? smelt.Reg Says the load is slow when it fires.
local Preview = {}
Preview.__index = Preview

local M = {}

---@param buf smelt.buf.Buf
---@param win smelt.win.Win
---@return smelt.SessionPreview
function M.new(buf, win)
  return setmetatable({ buf = buf, win = win }, Preview)
end

-- Render session `id` with `opts`, `{ width, height, updated_at_ms? }`, and
-- return what `smelt.session.render_preview_into` returns.
function Preview:render(id, opts)
  local key = id .. ":" .. tostring(opts.updated_at_ms or "")
  local fresh = key ~= self.key
  if fresh then self:cancel() end
  self.key = key
  self.args = { buf = self.buf, win = self.win, width = opts.width, height = opts.height,
    updated_at_ms = opts.updated_at_ms }
  local result = smelt.session.render_preview_into(id, self.args)
  if fresh and result and result.status == "pending" then
    self.timer = smelt.timer.after(LOADING_DELAY_MS, function()
      self.timer = nil
      -- Asking again for the same render reports the load without restarting it.
      local ok, now = pcall(smelt.session.render_preview_into, id, self.args)
      if ok and now and now.status == "pending" then self.buf:set_lines({ "  loading" }) end
    end)
  end
  return result
end

-- Forget the shown session, so rendering it again counts as new.
function Preview:clear()
  self:cancel()
  self.key = nil
end

-- Stop the pending "loading" message, such as when the window closes.
function Preview:cancel()
  if self.timer then self.timer:remove() end
  self.timer = nil
end

return M
