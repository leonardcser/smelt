-- Built-in /ps command. Lists background shell commands and opens their logs.

local declare = smelt.ui.declare
local LIST, LOGS = declare("ps"), declare("ps.logs")
local DIALOG_HEIGHT = "60%"

smelt.keymap.scope("ps", {
  desc = "/ps job list",
  extends = "dialog.view",
  actions = {
    kill    = "Kill the selected job",
    refresh = "Refresh the job list",
  },
  keys = {
    { "",  "<C-x>", "kill"    },
    { "",  "<M-d>", "kill"    },
    { "n", "dd",    "kill"    },
    { "",  "<C-r>", "refresh" },
  },
})

smelt.keymap.scope("ps.logs", {
  desc = "/ps job output",
  extends = "dialog.view",
  actions = { refresh = "Refresh the job output" },
  keys = { { "", "<C-r>", "refresh" } },
})
local label_value = smelt.label_value or require("smelt.label_value")

local function format_duration(ms)
  local secs = math.max(0, tonumber(ms) or 0) // 1000
  if secs < 60 then return string.format("%ds", secs) end
  if secs < 3600 then return string.format("%dm %02ds", secs // 60, secs % 60) end
  local h = secs // 3600
  local rest = secs % 3600
  return string.format("%dh %02dm", h, rest // 60)
end

local META_LABEL_WIDTH = 8

local function append_label_value(lines, label, value, width, opts)
  opts = opts or {}
  opts.label_width = opts.label_width or META_LABEL_WIDTH
  for _, line in ipairs(label_value.styled_lines(label, value, width, opts)) do
    lines[#lines + 1] = line
  end
end

local function render_job(job)
  local id = job.id or ""
  local elapsed = format_duration(job.elapsed_ms)
  local meta = string.format("  %-12s %8s  ", id, elapsed)
  local command = job.command or ""
  return {
    text = meta .. command,
    spans = {
      { text = meta, style = { dim = true } },
      { text = command, syntax = "bash" },
    },
    marks = { { col = 0, opts = { end_col = #meta, style = { dim = true } } } },
  }
end

local function job_key(job)
  return job.id
end

local function job_output(job)
  return smelt.process.output(job.id) or { running = false }
end

local function output_state(out)
  if out.running ~= false then return "running" end
  if out.termination == "oom" then return "out of memory" end
  if out.termination == "stopped" then return "stopped" end
  if out.termination == "signaled" then return "terminated" end
  if out.exit_code ~= nil then return "exited " .. tostring(out.exit_code) end
  return "exited"
end

local function meta_lines(job, out, width)
  local lines = {}
  if job.pid ~= nil then append_label_value(lines, "pid", job.pid, width) end
  append_label_value(lines, "status", output_state(out), width)
  append_label_value(lines, "duration", format_duration(job.elapsed_ms), width)
  append_label_value(lines, "command", job.command or "", width, { syntax = "bash" })
  lines[#lines + 1] = { { text = "" } }
  return lines
end

local function log_lines(job, out)
  if out.text == nil then
    return { "job " .. job.id .. " is no longer available" }
  end

  local lines = {}
  local text = out.text or ""
  if text:match("%S") then
    for line in (text .. "\n"):gmatch("([^\n]*)\n") do
      lines[#lines + 1] = line
    end
  else
    lines[#lines + 1] = "(no output yet)"
  end
  return lines
end

local function show_logs(job)
  local meta_buf = smelt.buf.new({ readonly = true })
  local log_buf = smelt.buf.new({ readonly = true })
  local meta_width = label_value.initial_dialog_width()

  local function refresh()
    for _, p in ipairs(smelt.process.list()) do
      if p.id == job.id then
        job.elapsed_ms = p.elapsed_ms
        job.command = p.command
        job.pid = p.pid
        break
      end
    end
    local out = job_output(job)
    if out.elapsed_ms ~= nil then
      job.elapsed_ms = out.elapsed_ms
    end
    if out.pid ~= nil then
      job.pid = out.pid
    end
    meta_buf:set_lines(meta_lines(job, out, meta_width))
    log_buf:set_lines(log_lines(job, out))
  end
  refresh()

  local meta_leaf = smelt.ui.text({ buf = meta_buf, wrap = false })
  meta_leaf:on("resized", function(ctx)
    meta_width = (ctx and ctx.content_width) or meta_leaf:content_width() or meta_width
    refresh()
  end)
  local log_leaf = smelt.ui.text({ buf = log_buf, interactive = true })
  log_leaf:set_scroll("tail")
  local timer = smelt.timer.every(1000, refresh)

  smelt.dialog.new({
    name = LOGS,
    title  = "ps " .. tostring(job.id or ""),
    height = DIALOG_HEIGHT,
    panels = {
      { meta_leaf, height = "fit" },
      { log_leaf,  height = "fill" },
    },
    focus      = log_leaf,
    scope      = "ps.logs",
    actions    = {
      refresh = function() refresh() end,
    },
    on_close = function()
      if timer then timer:remove(); timer = nil end
    end,
  }):wait()
end

local function open_ps()
  while true do
    local rows = smelt.process.list()
    local list = smelt.list.new({
      items = rows,
      render = render_job,
      empty_text = "  (no jobs)",
    })

    local function refresh_list()
      rows = smelt.process.list()
      list:set_items(rows, { key = job_key })
    end

    local function kill_selected()
      local job = list:selected()
      if not job then return end
      local index = list:cursor()
      smelt.process.stop(job.id)
      for i, row in ipairs(rows) do
        if row.id == job.id then table.remove(rows, i); break end
      end
      list:set_items(rows)
      list:set_cursor(index)
    end

    local kill_key = smelt.keymap.label(smelt.keymap.key_for("ps", "kill", "i"))
    local timer = smelt.timer.every(1000, refresh_list)
    local picked = smelt.dialog.new({
      name = LIST,
      title = kill_key and ("ps · " .. kill_key .. ": kill") or "ps",
      height = DIALOG_HEIGHT,
      panels = { { list:win(), height = "fill" } },
      focus = list:win(),
      scope = "ps",
      actions = {
        kill      = kill_selected,
        refresh   = refresh_list,
      },
      on_submit = function(dialog)
        local job = list:selected()
        if job then dialog:resolve(job) end
      end,
      on_close = function()
        if timer then timer:remove(); timer = nil end
      end,
    }):wait()

    if not picked then break end
    show_logs(picked)
  end
end

smelt.cmd.register("ps", function()
  smelt.spawn(open_ps)
end, { desc = "show and manage running commands", busy = "run" })
