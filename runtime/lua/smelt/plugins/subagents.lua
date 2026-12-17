-- /subagents: watch live transcripts and stop running agents.
local frame = require("smelt.chrome.frame")
local glyphs = require("smelt.chrome.glyphs")
local rows = require("smelt.widgets.rows")
local spans = require("smelt.widgets.spans")
local kit = require("smelt.widgets.panes")
local ui = smelt.ui
local compose = ui.composer("subagents", { root = { "list", "preview" } }, "overlay")
local TRANSCRIPT = ui.declare("subagents.transcript")
local M = {}

smelt.keymap.scope("subagents", {
  desc = "/subagents viewer",
  extends = "dialog.view",
  actions = {
    stop = "Stop the selected agent",
    switch_pane = "Switch between the run list and its transcript",
  },
  keys = {
    { "", "<C-x>", "stop" },
    { "", "<M-d>", "stop" },
    { "", "<Tab>", "switch_pane" },
  },
})

smelt.keymap.scope("subagents.runs", {
  desc = "/subagents run list",
  actions = { stop = "Stop the selected agent" },
  keys = { { "n", "dd", "stop" } },
})

smelt.keymap.scope("subagents.transcript", {
  desc = "/subagents transcript",
  extends = "dialog.view",
  actions = { stop = "Stop the agent", close = "Close the viewer" },
  keys = { { "", "<C-x>", "stop" }, { "", "<C-c>", "close" } },
})

local ACTIVE = { running = true, queued = true, waiting = true }
-- The status mark of each agent status, and the time column of settled ones.
local STATES = {
  running = { "running" }, queued = { "waiting", "queued" }, waiting = { "waiting", "waiting" },
  completed = { "ok", "done" }, cancelled = { "stopped", "stopped" },
  failed = { "failed", "failed" }, blocked = { "failed", "blocked" },
}

-- Arrange runs as a tree under `parent_agent_id`. Siblings with active work in
-- their subtree come first; otherwise the observed order is kept. Each run
-- gets a `tree_prefix` gutter (`├─ ` / `└─ `).
local function ordered(runs)
  local by_id, children, roots, live = {}, {}, {}, {}
  for _, run in ipairs(runs) do by_id[run.id] = run end
  for _, run in ipairs(runs) do
    local parent = run.parent_agent_id
    if parent and by_id[parent] then
      children[parent] = children[parent] or {}
      table.insert(children[parent], run)
    else
      table.insert(roots, run)
    end
  end
  -- Whether the run or any descendant is active. Marked false before the
  -- descent so a parent cycle ends instead of recursing.
  local function is_live(run)
    if live[run.id] == nil then
      live[run.id] = false
      local result = ACTIVE[run.status] or false
      for _, child in ipairs(children[run.id] or {}) do result = is_live(child) or result end
      live[run.id] = result
    end
    return live[run.id]
  end
  local function active_first(list)
    local first, rest = {}, {}
    for _, run in ipairs(list) do table.insert(is_live(run) and first or rest, run) end
    for _, run in ipairs(rest) do table.insert(first, run) end
    return first
  end
  local result, seen = {}, {}
  local function visit(run, rails, is_last, depth)
    if seen[run.id] then return end
    seen[run.id] = true
    run.tree_prefix = depth == 0 and "" or (table.concat(rails) .. (is_last and "└─ " or "├─ "))
    table.insert(result, run)
    local kids = active_first(children[run.id] or {})
    local next_rails = {}
    for i, rail in ipairs(rails) do next_rails[i] = rail end
    if depth > 0 then table.insert(next_rails, is_last and "   " or "│  ") end
    for i, child in ipairs(kids) do visit(child, next_rails, i == #kids, depth + 1) end
  end
  roots = active_first(roots)
  for i, run in ipairs(roots) do visit(run, {}, i == #roots, 0) end
  -- Runs caught in a parent cycle have no root; list them flat.
  for _, run in ipairs(runs) do visit(run, {}, true, 0) end
  return result
end

-- The status mark kind of `run`, and the text of its time column: how long
-- it has run while running, else how it ended.
local function state(run)
  local entry = STATES[run.status] or STATES.queued
  if entry[1] == "running" then return "running", run.elapsed_ms and kit.duration(run.elapsed_ms) or "running" end
  return entry[1], entry[2]
end

local function render(run, width)
  width = width or 60
  local kind, time = state(run)
  local glyph, gstyle = glyphs.status(kind)
  local detail = run.activity ~= "" and run.activity or run.task or ""
  local cells = {
    { text = run.tree_prefix or "", style = { fg = "Comment" } },
    { text = glyph, style = gstyle, nogap = true },
    { text = run.title or run.id, flex = true, style = { fg = false, bold = kind == "running" } },
    { text = detail, w = math.floor(width * 0.35), min = 90, style = { fg = "Comment" } },
    { text = run.total_tokens and smelt.text.format_tokens(run.total_tokens) or "", w = 6, align = "right",
      min = 50, style = { fg = "Comment" } },
    { text = time, w = 7, align = "right", style = kind == "failed" and { fg = "ErrorMsg" } or { fg = "Comment" } },
  }
  if cells[1].text == "" then
    table.remove(cells, 1)
    cells[1].nogap = nil
  end
  local row = spans.cells(width, cells)
  return { text = spans.text(row), spans = row }
end

local function summary(entries)
  local running, failed = 0, 0
  for _, run in ipairs(entries) do
    local kind = state(run)
    if kind == "running" then running = running + 1 elseif kind == "failed" then failed = failed + 1 end
  end
  local parts = {}
  if running > 0 then parts[#parts + 1] = running .. " running" end
  if failed > 0 then parts[#parts + 1] = failed .. " failed" end
  if #parts == 0 and #entries > 0 then parts[1] = #entries .. " done" end
  if #parts == 0 then return nil end
  return table.concat(parts, " " .. glyphs.sep .. " ")
end

-- A transcript window bound to agent sessions as they are selected.
local function transcript_pane(opts)
  local buf = smelt.buf.new({ readonly = true })
  local win = smelt.ui.text({ buf = buf, wrap = false, interactive = opts and opts.interactive })
  win:configure({ hide_cursor = true })
  local view = require("smelt.session_preview").new(buf, win)
  local pane = { win = win }
  function pane.show(run)
    if not run then
      view:clear()
      buf:set_lines({})
      return
    end
    local rect = win:rect()
    if not rect or rect.height < 1 then return end
    local ok, result = pcall(view.render, view, run.session_id, {
      width = win:content_width() or 80, height = rect.height,
    })
    if not ok then
      buf:set_lines(rows.empty("transcript unavailable: " .. tostring(result)))
    elseif result and result.status == "ready" and result.total_rows == 0 then
      buf:set_lines(rows.empty("waiting for the first response"))
    end
  end
  function pane.close() view:cancel() end
  return pane
end

-- Problems the transcript cannot show: a failed restore or archive.
local function problem(restore_error, run)
  if restore_error then return "agent restoration failed; retrying: " .. restore_error end
  return run and run.persistence_error and ("archive failed: " .. run.persistence_error) or nil
end

-- Shows `run`'s transcript full screen. Returns "close" when the whole
-- viewer should close rather than go back to the run list.
local function show_transcript(parent_id, run)
  local pane = transcript_pane({ interactive = true })
  local function refresh()
    for _, r in ipairs(smelt.agent.runs(parent_id) or {}) do
      if r.id == run.id then run = r end
    end
    pane.show(run)
  end
  pane.win:on("resized", refresh)
  local timer = smelt.timer.every(1000, refresh)
  local dialog
  dialog = smelt.dialog.new({
    name = TRANSCRIPT,
    kind = "view", placement = "page",
    title = "subagents " .. glyphs.crumb .. " " .. (run.title or run.id),
    context = function()
      local _, time = state(run)
      local parts = { time }
      if run.total_tokens then parts[#parts + 1] = smelt.text.format_tokens(run.total_tokens) .. " tokens" end
      return table.concat(parts, " " .. glyphs.sep .. " ")
    end,
    hints = function()
      local hints = { { "esc", "back" } }
      if ACTIVE[run.status] then hints[#hints + 1] = { action = "stop", mode = "i" } end
      hints[#hints + 1] = kit.KEYS
      return hints
    end,
    panels = { { pane.win, height = "fill" } },
    focus = pane.win,
    scope = "subagents.transcript",
    actions = {
      stop = function() smelt.agent.stop(parent_id, run.id); refresh() end,
      close = function() dialog:resolve("close") end,
    },
    on_close = function()
      if timer then timer:remove(); timer = nil end
      pane.close()
    end,
  })
  return dialog:wait()
end

local function open()
  local parent_id = smelt.session.info().id
  while true do
    local entries, restore_error = {}, nil
    local list = smelt.list.new({
      items = entries,
      render = render,
      empty_text = "no subagents in this session",
      hide_cursor = true,
      pad_left = frame.pad("view"),
    })
    local pane
    local function load()
      local ok, runs = pcall(smelt.agent.runs, parent_id)
      if not ok then
        restore_error = tostring(runs)
        return
      end
      restore_error = nil
      entries = ordered(runs)
    end
    local function show_preview() pane.show(list:selected()) end
    local function refresh()
      load()
      list:set_items(entries, { key = function(run) return run.id end })
      if pane then show_preview() end
    end
    load()
    list:set_items(entries)

    local function stop()
      local run = list:selected()
      if run and ACTIVE[run.status] then
        smelt.agent.stop(parent_id, run.id)
        refresh()
      end
    end
    list:win():scope("subagents.runs", { stop = stop })

    local parts = { list = ui.leaf(list:win()) }
    local panels = { { parts.list, height = "fit" } }
    if #entries > 0 or restore_error then
      pane = transcript_pane({ interactive = true })
      list:win():on("cursor_moved", show_preview)
      pane.win:on("resized", show_preview)
      local heading = frame.section(function()
        local run = list:selected()
        local issue = problem(restore_error, run)
        if issue then return issue end
        return run and ("transcript " .. glyphs.sep .. " " .. (run.title or run.id)) or "transcript"
      end, "view")
      parts.preview = ui.vbox({ { heading, height = 1 }, { ui.leaf(pane.win), height = "fill" } })
      panels[2] = { parts.preview, height = "fill" }
    end

    local timer = smelt.timer.every(250, refresh)
    local picked = ui.show({
      name = "subagents",
      kind = "list", placement = "page",
      title = "subagents",
      context = function() return summary(entries) end,
      hints = function()
        local run = list:selected()
        local hints = {}
        if run then hints[1] = { "enter", "transcript" } end
        if run and ACTIVE[run.status] then hints[#hints + 1] = { action = "stop", mode = "i" } end
        hints[#hints + 1] = { "f1", "keys" }
        return hints
      end,
      layout = compose("root", {
        default = ui.vbox(panels), parts = parts,
        required = pane and { "list", "preview" } or { "list" },
        data = { selected = list:selected(), focus = "list" },
      }),
      focus = list:win(),
      scope = "subagents",
      actions = {
        stop = stop,
        switch_pane = function()
          if not pane then return end
          if pane.win:focused() then list:win():focus() else pane.win:focus() end
        end,
      },
      on_submit = function(dialog)
        local run = list:selected()
        if run then dialog:resolve(run) end
      end,
      on_close = function()
        if timer then timer:remove(); timer = nil end
        if pane then pane.close() end
      end,
    }):wait()

    if not picked or show_transcript(parent_id, picked) == "close" then break end
  end
end

function M.open()
  smelt.spawn(open)
end

if smelt.frontend.is_interactive() then
  smelt.cmd.register("subagents", M.open, { desc = "Inspect agents and their live read-only transcripts", busy = "run" })
end
return M
