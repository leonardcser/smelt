-- Built-in /ps command. Lists the session's background shell commands, running
-- and finished, with a live preview of the selected one, and opens its full
-- output.

local frame = require("smelt.chrome.frame")
local glyphs = require("smelt.chrome.glyphs")
local spans = require("smelt.widgets.spans")
local declare = smelt.ui.declare
local LIST, LOGS = declare("ps"), declare("ps.logs")

smelt.keymap.scope("ps", {
  desc = "Processes",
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
  desc = "Process output",
  extends = "dialog.view",
  actions = { kill = "Stop the process", refresh = "Refresh the output" },
  keys = { { "", "x", "kill" }, { "", "<C-r>", "refresh" } },
})

local function duration(ms)
  local secs = math.max(0, tonumber(ms) or 0) // 1000
  if secs < 60 then return secs .. "s" end
  if secs < 3600 then return (secs // 60) .. "m" end
  return string.format("%dh %02dm", secs // 3600, (secs % 3600) // 60)
end

-- List rows and output snapshots carry the same lifecycle fields.
local function state(job)
  if job.stopping then return "stopped", "stopping" end
  if job.running then return "running", duration(job.elapsed_ms) end
  if job.exit_code == 0 then return "ok", "done" end
  if job.termination == "stopped" or job.termination == "signaled" then return "stopped", "stopped" end
  return "failed", "exit " .. tostring(job.exit_code or "?")
end

local function render(job, width)
  width = width or 60
  local kind, time = state(job)
  local glyph, gstyle = glyphs.status(kind)
  local cells = {
    { text = glyph, style = gstyle },
    { text = job.id or "", w = width >= 60 and 14 or nil, flex = width < 60, style = { fg = false, bold = kind == "running" } },
    { text = job.command or "", flex = true, min = 60, style = { fg = "Comment" } },
    { text = time, w = 7, align = "right", style = kind == "failed" and { fg = "ErrorMsg" } or { fg = "Comment" } },
  }
  local row = spans.cells(width, cells)
  return { text = spans.text(row), spans = row }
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

local function show_output(id)
  local job
  local buf = smelt.buf.new({ readonly = true, mode = "ansi" })
  local win = smelt.ui.text({ buf = buf, interactive = true, pad_left = frame.pad("view") })
  local function refresh()
    job = smelt.process.output(id) or { running = false }
    buf:set_source(table.concat(output_lines(job), "\n"))
  end
  refresh()
  win:set_scroll("tail")
  local timer = smelt.timer.every(1000, refresh)
  local function context()
    local kind, time = state(job)
    local parts = { kind == "running" and ("running " .. time) or time }
    if job.pid then parts[#parts + 1] = "pid " .. job.pid end
    return table.concat(parts, " " .. glyphs.sep .. " ")
  end
  smelt.dialog.new({
    name = LOGS,
    kind = "view",
    title = "processes " .. glyphs.crumb .. " " .. tostring(id),
    context = context,
    hints = function() return hints(job, { "esc", "back" }) end,
    panels = { { win, height = "fill" } },
    focus = win,
    scope = "ps.logs",
    actions = {
      refresh = refresh,
      kill = function() stop(job, id); refresh() end,
    },
    on_close = function() if timer then timer:remove(); timer = nil end end,
  }):wait()
end

local function open_ps()
  while true do
    local rows = smelt.process.list({ finished = true })
    local list = smelt.list.new({
      items = rows,
      render = render,
      empty_text = "no background processes",
      hide_cursor = true,
      pad_left = frame.pad("view"),
    })
    local preview_buf = smelt.buf.new({ readonly = true, mode = "ansi" })
    local preview = smelt.ui.text({ buf = preview_buf, wrap = false, pad_left = frame.pad("view") })
    local function show_preview()
      local job = list:selected()
      preview_buf:set_source(job and table.concat(output_lines(smelt.process.output(job.id), 40), "\n") or "")
      preview:set_scroll("tail")
    end
    list:win():on("cursor_moved", show_preview)

    local function refresh_list()
      rows = smelt.process.list({ finished = true })
      list:set_items(rows, { key = function(job) return job.id end })
      show_preview()
    end

    local function kill_selected()
      local job = list:selected()
      if not job then return end
      stop(job)
      refresh_list()
    end

    local panels = { { smelt.ui.leaf(list:win()), height = "fit" } }
    if #rows > 0 then
      panels[#panels + 1] = { frame.divider(), height = 1 }
      panels[#panels + 1] = { preview, height = "fill" }
    end
    show_preview()

    local timer = smelt.timer.every(1000, refresh_list)
    local picked = smelt.dialog.new({
      name = LIST,
      kind = "list",
      title = "processes",
      context = function() return summary(rows) end,
      hints = function()
        if #rows == 0 then return { { "esc", "close" } } end
        return hints(list:selected(), { "enter", "output" })
      end,
      panels = panels,
      focus = list:win(),
      scope = "ps",
      actions = { kill = kill_selected, refresh = refresh_list },
      on_submit = function(dialog)
        local job = list:selected()
        if job then dialog:resolve(job) end
      end,
      on_close = function() if timer then timer:remove(); timer = nil end end,
    }):wait()

    if not picked then break end
    show_output(picked.id)
  end
end

smelt.cmd.register("ps", function()
  smelt.spawn(open_ps)
end, { desc = "show and manage background commands", busy = "run" })
