-- Built-in /ps command. Lists the session's background shell commands, running
-- and finished, with a live preview of the selected one, and opens its full
-- output.

local frame = require("smelt.chrome.frame")
local glyphs = require("smelt.chrome.glyphs")
local duration = require("smelt.widgets.panes").duration
local declare = smelt.ui.declare
local LIST = declare("ps", { panels = { "preview" } })
local LOGS = declare("ps.logs")

smelt.keymap.scope("ps", {
  description = "Processes",
  extends = "dialog.view",
  actions = {
    kill    = "Stop the selected process",
    refresh = "Refresh the list",
  },
  keys = {
    { "",  "x",     "kill"    },
    { "",  "<C-x>", "kill"    },
    { "",  "<M-d>", "kill"    },
    { "n", "dd",    "kill"    },
    { "",  "<C-r>", "refresh" },
  },
})

smelt.keymap.scope("ps.logs", {
  description = "Process output",
  extends = "dialog.view",
  actions = { kill = "Stop the process", refresh = "Refresh the output" },
  keys = { { "", "x", "kill" }, { "", "<C-r>", "refresh" } },
})

-- List rows and output snapshots carry the same lifecycle fields.
local function state(job)
  if job.stopping then return "stopped", "stopping" end
  if job.running then return "running", duration(job.elapsed_ms) end
  if job.exit_code == 0 then return "ok", "done" end
  if job.termination == "stopped" or job.termination == "signaled" then return "stopped", "stopped" end
  return "failed", "exit " .. tostring(job.exit_code or "?")
end

local function render(job, width)
  local kind, time = state(job)
  local glyph, gstyle = glyphs.status(kind)
  return { cells = {
    { name = "icon", text = glyph, style = gstyle },
    { name = "id", text = job.id or "", w = 14, flex = width < 60, style = { fg = false, bold = kind == "running" } },
    { name = "command", text = job.command or "", flex = true, min = 60, style = { fg = "Comment" } },
    { name = "status", text = time, w = 7, align = "right", style = { fg = kind == "failed" and "ErrorMsg" or "Comment" } },
  } }
end

local function summary(rows)
  local running, failed = 0, 0
  for _, job in ipairs(rows) do
    local kind = state(job)
    if job.running then running = running + 1 elseif kind == "failed" then failed = failed + 1 end
  end
  local parts = {}
  if running > 0 then parts[#parts + 1] = running .. " running" end
  if failed > 0 then parts[#parts + 1] = failed .. " failed" end
  if #parts == 0 and #rows > 0 then parts[1] = #rows .. " finished" end
  return table.concat(parts, " " .. glyphs.sep .. " ")
end

local function output_lines(out, limit)
  local text = out and out.text
  if not text then return { "no longer available" } end
  local lines = {}
  for line in (text .. "\n"):gmatch("([^\n]*)\n") do lines[#lines + 1] = line end
  while #lines > 0 and lines[#lines] == "" do lines[#lines] = nil end
  if #lines == 0 then return { "no output yet" } end
  if limit and #lines > limit then
    local tail = {}
    for i = #lines - limit + 1, #lines do tail[#tail + 1] = lines[i] end
    return tail
  end
  return lines
end

local function stop(job, id)
  if job.running and not job.stopping then smelt.process.stop(id or job.id) end
end

-- `first`, then stopping `job` while it runs, then the keys help.
local function hints(job, first)
  local out = { first }
  if job and job.running and not job.stopping then out[#out + 1] = { action = "kill", label = "stop" } end
  out[#out + 1] = { "f1", "keys" }
  return out
end

local function output(id)
  local job
  local buf = smelt.buf.new({ readonly = true, mode = "ansi" })
  local win = smelt.ui.text({ buf = buf, interactive = true })
  local function refresh()
    job = smelt.process.output(id) or { running = false }
    buf:set_source(table.concat(output_lines(job), "\n"))
  end
  refresh()
  win:set_scroll("tail")
  local function context()
    local kind, time = state(job)
    local parts = { kind == "running" and ("running " .. time) or time }
    if job.pid then parts[#parts + 1] = "pid " .. job.pid end
    return table.concat(parts, " " .. glyphs.sep .. " ")
  end
  return {
    name = LOGS,
    kind = "view",
    title = "processes " .. glyphs.crumb .. " " .. tostring(id),
    context = context,
    hints = function() return hints(job, { "esc", "back" }) end,
    panels = { { win, height = "fill" } },
    focus = win,
    scope = "ps.logs",
    on_show = function() return smelt.timer.every(1000, refresh) end,
    actions = {
      refresh = refresh,
      kill = function() stop(job, id); refresh() end,
    },
  }
end

local function preview(ctx)
  local buf = smelt.buf.new({ readonly = true, mode = "ansi" })
  local win = smelt.ui.text({ buf = buf, wrap = false })
  ctx.on_select(function(job)
    buf:set_source(job and table.concat(output_lines(smelt.process.output(job.id), 40), "\n") or "")
    win:set_scroll("tail")
  end)
  return smelt.ui.vbox({ { frame.divider(), height = 1 }, { smelt.ui.leaf(win), height = "fill" } })
end

local function open_ps()
  local rows = {}
  local list = smelt.list.new({
    name = LIST, render = render, empty_text = "no background processes", hide_cursor = true,
  })
  local subscribe, publish = smelt.ui.selection()
  list:win():on("cursor_moved", function() publish(list:selected()) end)

  local function refresh_list()
    rows = smelt.process.list({ finished = true })
    list:set_items(rows, { key = function(job) return job.id end })
    publish(list:selected())
  end
  local function kill_selected()
    local job = list:selected()
    if not job then return end
    stop(job)
    refresh_list()
  end

  smelt.dialog.new({
    name = LIST, kind = "list", title = "processes",
    context = function() return summary(rows) end,
    hints = function()
      if #rows == 0 then return { { "esc", "close" } } end
      return hints(list:selected(), { "enter", "output" })
    end,
    on_select = subscribe,
    panels = {
      { list:win(), height = "fit" },
      { preview, name = "preview", height = "fill" },
    },
    focus = list:win(), scope = "ps",
    actions = { kill = kill_selected, refresh = refresh_list },
    on_show = function()
      refresh_list()
      return smelt.timer.every(1000, refresh_list)
    end,
    on_submit = function(dialog)
      local job = list:selected()
      if job then dialog:detail(output(job.id)) end
    end,
  }):wait()
end

smelt.cmd.register("ps", function()
  smelt.spawn(open_ps)
end, { description = "show and manage background commands", busy = "run" })
