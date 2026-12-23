-- The default consumer of notice events. Only plain data survives a reload;
-- the overlay, callbacks and deadline timer belong to this generation.
local state = smelt.state.get("smelt.toasts")
local now = smelt.time.monotonic_ms
local overlay, timer
local paused = smelt.signal.get("docked_dialog")
local marks = {
  info = { "i", "SmeltHeading" }, success = { "✓", "SmeltSuccess" },
  warn = { "!", "WarningMsg" }, error = { "×", "ErrorMsg" },
}
smelt.signal.new("notification_visible", false)

local function hide()
  if timer then timer:remove(); timer = nil end
  if overlay then
    overlay:close()
    overlay = nil
    smelt.signal.set("notification_visible", false)
  end
end

local function dismiss()
  if not state.current then return false end
  hide()
  state.current = nil
  return true
end

local function show(item)
  local buf = smelt.buf.new()
  local win = smelt.win.new(buf, {
    name = "smelt.toast", surface = "selectable_text", scrollbar = false, wrap = false, pad_right = 1,
  })
  local mark = marks[item.kind]
  local indent, gap = "  ", " "
  local prefix_width = smelt.text.width(indent .. mark[1] .. gap)
  win:set_renderer(function()
    local room = math.max(0, win:content_width() - prefix_width - 2)
    buf:set_lines({ {
      { text = indent }, { text = mark[1], style = { fg = mark[2], bold = true } },
      { text = gap .. smelt.text.fit(item.summary, room, { pad = false }) },
    } })
  end)
  local standalone = smelt.cli.command() ~= nil
  overlay = smelt.overlay.new({
    layout = smelt.ui.leaf(win), width = "100%", height = 1,
    modal = false, resizable = false, border = "none",
    anchor = standalone and "dock_bottom" or "popup",
    target = not standalone and "prompt" or nil,
    fallback = not standalone and smelt.prompt.win or nil,
    z = standalone and 51 or 40,
  })
  smelt.signal.set("notification_visible", true)
end

local function resume()
  local item = state.current
  if not item or paused or overlay then return end
  if not item.sticky then
    local remaining = item.remaining or (item.deadline - now())
    if remaining <= 0 then dismiss(); return end
    item.deadline, item.remaining = now() + remaining, nil
    timer = smelt.timer.after(remaining, function()
      if state.current == item and not paused then dismiss() end
    end)
  end
  show(item)
end

local function on_dialog(open)
  paused = open
  if not open then resume(); return end
  local item = state.current
  if item and item.deadline then
    item.remaining, item.deadline = item.deadline - now(), nil
  end
  hide()
end

local function receive(event)
  local summary = event.body:match("^[^\r\n]*")
  if paused and event.kind == "success" then
    smelt.events.emit("view_notice", summary)
    return
  end
  hide()
  state.current = {
    kind = event.kind, source = event.source, summary = summary,
    scope = event.scope, operation = event.operation, session_id = event.session_id,
    sticky = event.sticky, remaining = 5000,
  }
  resume()
end

local function invalidate(event)
  local item = state.current
  if not item then return end
  local scope = event.scope
  if scope == "session_loading" then
    if not item.sticky then dismiss() end
  elseif scope == "session" then
    if item.scope ~= "application" and item.scope ~= "workspace" then dismiss() end
  elseif scope == "turn" then
    if item.scope == "turn" or item.scope == "transient" or item.operation == "turn_start" then dismiss() end
  elseif scope == item.scope and event.operation == item.operation and event.session_id == item.session_id then
    dismiss()
  end
end

-- Register once, before user configuration. Showing a notice must not
-- replace a user binding or dismiss an item suspended behind a dialog.
local function escape()
  if not overlay then return false end
  return dismiss()
end

-- Vim keeps the first Esc in Insert and Visual mode, so the notice takes the
-- completed chord there. Without a description, help lists only plain Esc.
local function escape_chord(ctx)
  if not escape() then return false end
  if ctx.vim_mode_at_chord_start == "insert" then smelt.vim.set_mode("insert") end
end

--- Remove the bundled toast controller with `smelt.notify.toasts:remove()`.
--- Subscribe to `notice` and `notice_invalidated` to supply a different UI.
---@tier ui_host
---@type smelt.Reg
smelt.notify.toasts = smelt.reg.compose(
  smelt.keymap.set("", "<Esc>", escape, { scope = "prompt", description = "Dismiss notice" }),
  smelt.keymap.set("", "<Esc><Esc>", escape_chord, { scope = "prompt" }),
  smelt.keymap.set("", "<Esc>", escape, { scope = "transcript", description = "Dismiss notice" }),
  smelt.events.on("notice", receive),
  smelt.events.on("notice_invalidated", invalidate),
  smelt.events.on("ready", resume),
  smelt.signal.on("docked_dialog", on_dialog),
  smelt.events.on("input_activity", function()
    if not paused and state.current and not state.current.sticky then dismiss() end
  end),
  smelt.reg.new(dismiss)
)
