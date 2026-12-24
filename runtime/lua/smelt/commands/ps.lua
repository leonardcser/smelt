-- Built-in /ps command. Lists the session's background shell commands, running
-- and finished, with the latest output of the selected one. Enter opens its full
-- command, details and output.

local frame = require("smelt.chrome.frame")
local glyphs = require("smelt.chrome.glyphs")
local duration = require("smelt.widgets.panes").duration
local spans = require("smelt.widgets.spans")
local MUTED = { fg = "Comment" }
local SEP = " " .. glyphs.sep .. " "
-- Long lists and commands leave the output at least this much room.
local OUTPUT_HEIGHT = "min:8"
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

-- The status kind of a job and the word for it.
local function state(job)
  if job.stopping then return "stopped", "stopping" end
  if job.running then return "running", "running" end
  if job.exit_code == 0 then return "ok", "done" end
  if job.termination == "stopped" or job.termination == "signaled" then return "stopped", "stopped" end
  if job.exit_code then return "failed", "exit " .. job.exit_code end
  if job.termination then return "failed", job.termination end
  return "stopped", "ended"
end

-- What a job does, or its command, on one line.
local function name(job)
  return smelt.text.trim((job.description or job.command or ""):gsub("%s+", " "))
end

local function render(job)
  local kind, status = state(job)
  local glyph, gstyle = glyphs.status(kind)
  return { cells = {
    { name = "icon", text = glyph, style = gstyle },
    { name = "name", text = name(job), flex = true, style = { fg = false, bold = kind == "running" } },
    { name = "status", text = kind == "running" and "" or status, w = 8, align = "right",
      style = { fg = kind == "failed" and "ErrorMsg" or "Comment" } },
    { name = "time", text = job.elapsed_ms and duration(job.elapsed_ms) or "", w = 7, align = "right", style = MUTED },
  } }
end

-- A wall time, with its date unless that is today.
local function clock(ms)
  local today = smelt.time.format("%F") == smelt.time.format("%F", { at = ms })
  return smelt.time.format(today and "%H:%M:%S" or "%b %d %H:%M", { at = ms })
end

local function split(text)
  local lines = {}
  for line in (text .. "\n"):gmatch("([^\n]*)\n") do lines[#lines + 1] = line end
  return lines
end

-- How long a job ran, when and under which IDs, on one line.
local function status_line(job)
  local kind, status = state(job)
  local glyph, style = glyphs.status(kind)
  local facts = {}
  if job.elapsed_ms then
    facts[1] = (job.running and "" or "after ") .. smelt.text.format_duration(job.elapsed_ms)
  end
  if job.started_at_ms then
    facts[#facts + 1] = "started " .. clock(job.started_at_ms)
    if not job.running and job.elapsed_ms then
      facts[#facts + 1] = "ended " .. clock(job.started_at_ms + job.elapsed_ms)
    end
  end
  if job.pid then facts[#facts + 1] = "pid " .. job.pid end
  facts[#facts + 1] = job.id
  return {
    { text = glyph .. " " .. status, style = style },
    { text = (#facts > 0 and " " or "") .. table.concat(facts, SEP), style = MUTED },
  }
end

-- A node showing the whole command of a job above its facts, and a function
-- that sets the job. A command too long for the node scrolls on its own.
local function job_details()
  local command, facts = smelt.buf.new({ readonly = true }), smelt.buf.new({ readonly = true })
  local node = smelt.ui.vbox({
    { smelt.ui.leaf(smelt.ui.text({ buf = command })), height = "fit" },
    { smelt.ui.leaf(smelt.ui.text({ buf = facts })), height = "fit" },
  })
  return node, function(job)
    local lines = split(smelt.text.trim(job.command or ""))
    for i, line in ipairs(lines) do lines[i] = { { text = line, syntax = "bash" } } end
    command:set_lines(lines)
    lines = { "", status_line(job) }
    if job.cwd then lines[3] = { { text = "in " .. spans.path(job.cwd), style = MUTED } } end
    facts:set_lines(lines)
  end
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
  return table.concat(parts, SEP)
end

-- The text of an output snapshot, or its last `limit` lines.
local function output_text(out, limit)
  if not (out and out.text) then return "no longer available" end
  local text = out.text:gsub("\n+$", "")
  if text == "" then return "no output yet" end
  local lines = split(text)
  return table.concat(lines, "\n", limit and math.max(1, #lines - limit + 1) or 1)
end

local function stop(job)
  if job.running and not job.stopping then smelt.process.stop(job.id) end
end

-- `first`, then stopping `job` while it runs, then the keys help.
local function hints(job, first)
  local out = { first }
  if job and job.running and not job.stopping then out[#out + 1] = { action = "kill", label = "stop" } end
  out[#out + 1] = { "f1", "keys" }
  return out
end

local function output(selected)
  local job = {}
  for key, value in pairs(selected) do job[key] = value end
  local buf = smelt.buf.new({ readonly = true, mode = "ansi" })
  local win = smelt.ui.text({ buf = buf, interactive = true })
  local details, show_details = job_details()
  local function show()
    local out = smelt.process.output(job.id)
    for key, value in pairs(out or {}) do job[key] = value end
    if not out then job.running, job.stopping = false, false end
    buf:set_source(output_text(out))
    show_details(job)
  end
  local function refresh() smelt.spawn(show) end
  show_details(job)
  smelt.spawn(function()
    show()
    win:set_scroll("tail")
  end)
  return {
    name = LOGS,
    kind = "view",
    title = "processes " .. glyphs.crumb .. " " .. name(job),
    hints = function() return hints(job, { "esc", "back" }) end,
    panels = {
      { details, height = "fit" },
      { frame.section("output"), height = 1 },
      { win, height = OUTPUT_HEIGHT },
    },
    focus = win,
    scope = "ps.logs",
    on_show = function() return smelt.timer.every(1000, refresh) end,
    actions = {
      refresh = refresh,
      kill = function() stop(job); refresh() end,
    },
  }
end

local function preview(ctx)
  local buf = smelt.buf.new({ readonly = true, mode = "ansi" })
  local win = smelt.ui.text({ buf = buf, wrap = false })
  local selected
  ctx.on_select(function(job)
    selected = job
    smelt.spawn(function()
      local text = job and output_text(smelt.process.output(job.id), 40) or ""
      if selected ~= job then return end
      buf:set_source(text)
      win:set_scroll("tail")
    end)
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
    if job then stop(job); refresh_list() end
  end

  smelt.dialog.new({
    name = LIST, kind = "list", title = "processes",
    context = function() return summary(rows) end,
    hints = function()
      if #rows == 0 then return { { "esc", "close" } } end
      return hints(list:selected(), { "enter", "details" })
    end,
    on_select = subscribe,
    panels = {
      { list:win(), height = "fit" },
      { preview, name = "preview", height = OUTPUT_HEIGHT },
    },
    focus = list:win(), scope = "ps",
    actions = { kill = kill_selected, refresh = refresh_list },
    on_show = function()
      refresh_list()
      return smelt.timer.every(1000, refresh_list)
    end,
    on_submit = function(dialog)
      local job = list:selected()
      if job then dialog:detail(output(job)) end
    end,
  }):wait()
end

smelt.cmd.register("ps", function()
  smelt.spawn(open_ps)
end, { description = "show and manage background commands", busy = "run" })
