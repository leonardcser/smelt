-- A window that shows a session's transcript. A newly shown session leaves
-- the window blank while it loads, and says so only once the load is slow,
-- so fast loads never flash a message. What a session on another machine said
-- shows as plain text, because only that machine has its transcript.

-- A load says so only once it takes this long.
local LOADING_DELAY_MS = 150

---@class smelt.SessionPreview
---@field private buf smelt.buf.Buf
---@field private win smelt.win.Win
---@field private id? string The session the window shows or loads.
---@field private args? table The last `smelt.sessions.render_preview` options.
---@field private timer? smelt.Reg Says the load is slow when it fires.
---@field private text? { revision: string, width?: integer, page?: smelt.sessions.Page, err?: string } What a session elsewhere said.
---@field private reading? boolean A session elsewhere is being asked.
local Preview = {}
Preview.__index = Preview

local M = {}

-- How many of its latest messages are read from another machine.
local MESSAGES = 50

local function is_here(id)
  return smelt.frontend.on_session_machine() and not id:find("/", 1, true)
end

local function text_lines(page, width)
  local lines = {}
  for _, row in ipairs(page.rows) do
    local user = row.role == "user"
    if #lines > 0 then lines[#lines + 1] = "" end
    for _, line in ipairs(smelt.text.wrap_prefixed(row.text, width, { prefix = user and "> " or "", cont_prefix = user and "  " or "" })) do
      lines[#lines + 1] = { { text = line, style = user and { bold = true } or nil } }
    end
  end
  return lines
end

---@param buf smelt.buf.Buf
---@param win smelt.win.Win
---@return smelt.SessionPreview
function M.new(buf, win)
  return setmetatable({ buf = buf, win = win }, Preview)
end

-- Say so if what is asked for still loads after a while. `loading` tells.
---@private
function Preview:announce(loading)
  self.timer = smelt.timer.after(LOADING_DELAY_MS, function()
    self.timer = nil
    if loading() then self.buf:set_lines({ "  loading" }) end
  end)
end

-- Read the text of the session shown now, and again if that changed meanwhile.
---@private
function Preview:read()
  if self.reading then return end
  self.reading = true
  smelt.spawn(function()
    local id, revision = self.id, self.args.revision
    local ok, page, err = pcall(function() return smelt.sessions.get(id):messages({ limit = MESSAGES }) end)
    self.reading = false
    if not self.id or is_here(self.id) then return end
    if self.id ~= id or self.args.revision ~= revision then self:read() end
    if self.id ~= id then return end
    self:cancel()
    self.text = { revision = revision, page = ok and page or nil, err = ok and err or not ok and tostring(page) or nil }
    self:draw_text()
  end)
end

---@private
function Preview:draw_text()
  local text, width = self.text, self.args.width
  if text.width == width then return end
  text.width = width
  self.buf:set_lines(text.page and text_lines(text.page, width) or { "  " .. (text.err or "transcript unavailable") })
  self.win:set_scroll("tail")
end

---@private
function Preview:render_text(id, opts)
  local revision = id .. "@" .. tostring(opts.updated_at_ms)
  if id ~= self.id then
    self:cancel()
    self.text = nil
    smelt.sessions.clear_preview(self.win)
    self:announce(function() return not self.text end)
  end
  self.id, self.args = id, { width = opts.width, revision = revision }
  if self.text then self:draw_text() end
  if not self.text or self.text.revision ~= revision then self:read() end
  if not self.text then return { status = "pending" } end
  return { status = "ready", total_rows = self.text.page and #self.text.page.rows or 1 }
end

-- Render session `id` with `opts`, `{ width, height, agent?, updated_at_ms?, query?, history_index? }`, and
-- return what `smelt.sessions.render_preview` returns.
function Preview:render(id, opts)
  if not opts.agent and not is_here(id) then return self:render_text(id, opts) end
  local query = opts.history_index and opts.query
  -- A newer revision replaces what shows without blanking it first.
  local fresh = id ~= self.id or query ~= self.args.query or opts.history_index ~= self.args.history_index
  if fresh then self:cancel() end
  self.id = id
  self.args = { win = self.win, width = opts.width, height = opts.height,
    agent = opts.agent, updated_at_ms = opts.updated_at_ms, query = query, history_index = opts.history_index }
  local result = smelt.sessions.render_preview(id, self.args)
  if fresh and result and result.status == "pending" then
    self:announce(function()
      -- Asking again for the same render reports the load without restarting it.
      local ok, now = pcall(smelt.sessions.render_preview, id, self.args)
      return ok and now and now.status == "pending"
    end)
  end
  return result
end

-- An empty result set must also invalidate a load still in flight.
function Preview:clear()
  self:cancel()
  self.id, self.args, self.text = nil, nil, nil
  smelt.sessions.clear_preview(self.win)
  self.buf:set_lines({})
  self.win:set_scroll(1)
end

-- Stop the pending "loading" message, such as when the window closes.
function Preview:cancel()
  if self.timer then self.timer:remove() end
  self.timer = nil
end

return M
