-- The supervisor owns the process and final output. This view owns the
-- bounded live preview, keys and the choice to stop a job on close.
local panel
local state = smelt.state.get("smelt.shell")
local function output_buffer()
  return smelt.buf.new({ name = "smelt.shell.output", readonly = true })
end
-- Redeclare the bounded buffer during candidate loading, before the host
-- retires stale names. Only attach callbacks once the candidate commits.
local carried = state.job and output_buffer()
local max_lines = 10000
local status = {
  oom = "out of memory", signaled = "terminated by signal",
  stopped = "stopped", failed = "failed",
}

local function lines(text)
  local rows = {}
  for row in (text .. "\n"):gmatch("([^\n]*)\n") do rows[#rows + 1] = row end
  return rows
end

local function close()
  if panel then panel.overlay:close() end
end

local function open(event, buf)
  close()
  if not buf then
    buf = output_buffer()
    buf:set_lines({})
  end
  state.job = { id = event.id, command = event.command }
  local win = smelt.win.new(buf, {
    name = "smelt.shell", surface = "readonly_text", vim_enabled = smelt.settings.vim,
    scrollbar = true, pad_left = 1, pad_right = 1,
  })
  win:set_scroll("tail")
  local view = { id = event.id, buf = buf }
  local function stop() smelt.cmd.cancel_shell(view.id) end
  win:key("<C-c>", stop)
  win:key("<Esc>", close)
  win:key("q", close)
  view.overlay = smelt.overlay.new({
    layout = smelt.ui.leaf(win), anchor = "region", target = "workspace", attach = "s",
    width = "100%", height = "30%", min_height = 4, z = 45,
    title = " :!" .. event.command .. " ", border = "top",
    resizable = { top = true },
    on_close = function()
      stop()
      if panel == view then panel, state.job = nil, nil end
    end,
  })
  panel = view
  win:focus()
end

local function receive(event)
  if event.kind == "start" then open(event); return end
  if not panel or panel.id ~= event.id then return end
  if event.kind == "output" then
    panel.buf:append_lines(lines(event.text), max_lines)
  else
    state.job = nil
    local reason = status[event.termination] or (event.exit_code and "exit " .. event.exit_code) or "process exited"
    panel.buf:set_lines(lines(event.text))
    panel.buf:append_lines({ "", "[" .. reason .. "]" }, max_lines)
  end
end

--- Remove the bundled `:!` output panel with `smelt.cmd.shell_panel:remove()`.
--- Subscribe to the `shell` event for live output and the final document.
---@tier ui_host
---@type smelt.Reg
smelt.cmd.shell_panel = smelt.reg.compose(
  smelt.events.on("shell", receive),
  smelt.events.on("ready", function()
    if carried and state.job and not panel then open(state.job, carried) end
    carried = nil
  end),
  smelt.reg.new(function()
    close()
    state.job, carried = nil, nil
  end)
)
