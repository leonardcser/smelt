-- /subagents: watch live transcripts, stop running agents and work with one in
-- its own session, while this one goes on in the background. Lists the agents
-- that the backend runs, and every session a plugin adds with `add_source`.
local frame = require("smelt.chrome.frame")
local glyphs = require("smelt.chrome.glyphs")
local hints = require("smelt.chrome.hints")
local rows = require("smelt.widgets.rows")
local panes = require("smelt.widgets.panes")
local submission_status = require("smelt.submission_status")
local ui = smelt.ui
local compose = ui.composer("subagents", { root = { "list", "preview" } }, "overlay")
local TRANSCRIPT = ui.declare("subagents.transcript")
local M = {}

smelt.keymap.scope("subagents", {
  description = "/subagents viewer",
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
  description = "/subagents run list",
  actions = { stop = "Stop the selected agent", attach = "Open the selected agent's session" },
  keys = { { "n", "dd", "stop" }, { "n", "o", "attach" } },
})

smelt.keymap.scope("subagents.transcript", {
  description = "/subagents transcript",
  extends = "dialog.view",
  actions = { stop = "Stop the agent", attach = "Open the agent's session", close = "Close the viewer" },
  keys = { { "", "<C-x>", "stop" }, { "n", "o", "attach" }, { "", "<C-c>", "close" } },
})

local ACTIVE = { running = true, queued = true, waiting = true }

--- A session as a plugin shows it in `/subagents`. The viewer reads its
--- transcript and how the submission stands.
---@class smelt.plugins.subagents.Row
---@field session_id string Its session. List each one once.
---@field submission string The submission it works on, as in `Receipt.id`. The viewer can stop it.
---@field title string Names it in the list.
---@field task? string What it was asked to do.
---@field parent_session_id? string The listed session it shows under.
---@field started_at_ms? integer When it got the work, to show how long that takes.

local sources = {}

--- Show more agents in `/subagents`. `rows(session_id)` returns those that
--- belong to the current session `session_id`. The open viewer calls it several
--- times a second, so it must not wait: return what is known.
---@param rows fun(session_id: string): smelt.plugins.subagents.Row[]
---@return smelt.Reg
function M.add_source(rows)
  sources[#sources + 1] = rows
  return smelt.reg.new(function()
    for i, source in ipairs(sources) do
      if source == rows then table.remove(sources, i); return true end
    end
    return false
  end)
end

-- By submission, as last read: `{ status?, changed_at_ms?, mark?, saving,
-- settled, reading, read_at? }`. `mark` differs once the conversation changed.
local observed = {}
local READ_EVERY_MS = 1000

-- What is known of the submission in `row`, read again in the background.
local function observe(row)
  local seen = observed[row.submission]
  if not seen then
    seen = {}
    observed[row.submission] = seen
  end
  local now = smelt.time.monotonic_ms()
  if seen.settled or seen.reading or seen.read_at and now - seen.read_at < READ_EVERY_MS then return seen end
  seen.reading, seen.read_at = true, now
  smelt.spawn(function()
    local session = smelt.sessions.get(row.session_id)
    local status, ended = submission_status(session:receipt(row.submission):state())
    local live = not ended and session:status()
    local mark = live and live.activity.history_count or status
    -- A session saves just after it answers, so what changed is read twice.
    local changed = mark ~= seen.mark
    if changed or seen.saving then seen.changed_at_ms = smelt.time.monotonic_ms() end
    seen.status, seen.mark, seen.saving = status, mark, changed
    seen.settled = ended and not changed
    seen.reading = false
  end)
  return seen
end

local function session_run(row)
  local seen = observe(row)
  return {
    id = row.session_id, session_id = row.session_id, parent_agent_id = row.parent_session_id,
    title = row.title, task = row.task, status = seen.status, changed_at_ms = seen.changed_at_ms,
    elapsed_ms = row.started_at_ms and smelt.time.now_ms() - row.started_at_ms,
    attach = function() smelt.detach(row.session_id) end,
    stop = function()
      seen.read_at = nil
      smelt.spawn(function() smelt.sessions.get(row.session_id):receipt(row.submission):cancel() end)
    end,
  }
end

local function all_runs(session_id)
  local runs = smelt.agent.runs(session_id)
  for _, run in ipairs(runs) do
    if run.capabilities.stop then
      run.stop = function() smelt.agent.stop(session_id, run.id) end
    end
  end
  for _, source in ipairs(sources) do
    for _, row in ipairs(source(session_id)) do runs[#runs + 1] = session_run(row) end
  end
  return runs
end

local function can_stop(run) return run and run.stop and ACTIVE[run.status] end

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
-- it has run while running, else how it ended. Blank until that is known.
local function state(run)
  if not run.status then return "waiting", "" end
  local entry = STATES[run.status] or STATES.queued
  if entry[1] == "running" then return "running", run.elapsed_ms and panes.duration(run.elapsed_ms) or "running" end
  return entry[1], entry[2]
end

-- The tool call `run` works on, or its task until it makes one. Nil once it ends.
local function activity(run)
  if not ACTIVE[run.status] then return nil end
  local call = (smelt.agent.recent_calls(run.session_id, 1) or {})[1]
  if not call then return run.task end
  return call.summary == "" and call.name or (call.name .. " " .. call.summary)
end

local function render(run, width)
  local kind, time = state(run)
  local glyph, gstyle = glyphs.status(kind)
  local tokens = run.total_tokens and smelt.text.format_tokens(run.total_tokens) or ""
  return { cells = {
    { name = "tree", text = run.tree_prefix, style = { fg = "Comment" } },
    { name = "icon", text = glyph, style = gstyle, nogap = true },
    { name = "title", text = run.title or run.id, flex = true, style = { fg = false, bold = kind == "running" } },
    { name = "activity", text = activity(run) or "", w = math.floor(width * 0.35), min = 90, style = { fg = "Comment" } },
    { name = "tokens", text = tokens, w = 6, align = "right", min = 50, style = { fg = "Comment" } },
    { name = "status", text = time, w = 7, align = "right", style = { fg = kind == "failed" and "ErrorMsg" or "Comment" } },
  } }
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
      width = win:content_width() or 80, height = rect.height, updated_at_ms = run.changed_at_ms,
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

-- Work with the agent in its own session. The one it works for goes on in the
-- background.
local function attach(browser, run)
  if not run or not run.attach then return end
  browser:close()
  run.attach()
end

local function show_transcript(browser, parent_id, run)
  local pane = transcript_pane({ interactive = true })
  local function refresh()
    for _, r in ipairs(all_runs(parent_id)) do
      if r.id == run.id then run = r end
    end
    pane.show(run)
    hints.refresh()
  end
  pane.win:on("resized", refresh)
  browser:detail({
    name = TRANSCRIPT,
    kind = "view",
    title = "subagents " .. glyphs.crumb .. " " .. (run.title or run.id),
    context = function()
      local _, time = state(run)
      local parts = { time }
      if run.total_tokens then parts[#parts + 1] = smelt.text.format_tokens(run.total_tokens) .. " tokens" end
      return table.concat(parts, " " .. glyphs.sep .. " ")
    end,
    hints = function()
      local keys = { { "esc", "back" } }
      if can_stop(run) then keys[#keys + 1] = { action = "stop", mode = "i" } end
      if run.attach then keys[#keys + 1] = { action = "attach" } end
      keys[#keys + 1] = panes.KEYS
      return keys
    end,
    panels = { { pane.win, height = "fill" } },
    focus = pane.win,
    scope = "subagents.transcript",
    actions = {
      stop = function()
        if can_stop(run) then run.stop(); refresh() end
      end,
      attach = function() attach(browser, run) end,
      close = function() browser:close() end,
    },
    on_show = function() return smelt.timer.every(1000, refresh) end,
    on_close = pane.close,
  })
end

function M.open()
  smelt.spawn(function()
    local parent_id = smelt.session.info().id
    observed = {}
    local entries, restore_error = {}, nil
    local list = smelt.list.new({
      name = "subagents", items = entries, render = render,
      empty_text = "no subagents in this session",
      hide_cursor = true,
    })
    local pane = transcript_pane({ interactive = true })
    local function load()
      local ok, runs = pcall(all_runs, parent_id)
      if not ok then
        restore_error = tostring(runs)
        return
      end
      restore_error = nil
      entries = ordered(runs)
    end
    local function show_preview()
      pane.show(list:selected())
      -- An agent that ended cannot be stopped any more.
      hints.refresh()
    end
    local function refresh()
      load()
      list:set_items(entries, { key = function(run) return run.id end })
      show_preview()
    end
    load()
    list:set_items(entries)

    local function stop()
      local run = list:selected()
      if can_stop(run) then
        run.stop()
        refresh()
      end
    end
    local browser
    list:win():scope("subagents.runs", {
      stop = stop,
      attach = function() attach(browser, list:selected()) end,
    })

    list:win():on("cursor_moved", show_preview)
    pane.win:on("resized", show_preview)
    -- Agents can appear while the viewer is open, so the transcript always
    -- has its place, without a heading until there is something to show.
    local heading = frame.section(function()
      local run = list:selected()
      local issue = problem(restore_error, run)
      if issue then return issue end
      return run and ("transcript " .. glyphs.sep .. " " .. (run.title or run.id)) or ""
    end)
    local parts = {
      list = ui.leaf(list:win()),
      preview = ui.vbox({ { heading, height = 1 }, { ui.leaf(pane.win), height = "fill" } }),
    }

    browser = ui.show({
      name = "subagents",
      kind = "list",
      title = "subagents",
      context = function() return summary(entries) end,
      hints = function()
        local run = list:selected()
        local keys = {}
        if run then keys[1] = { "enter", "transcript" } end
        if can_stop(run) then keys[#keys + 1] = { action = "stop", mode = "i" } end
        if run and run.attach then keys[#keys + 1] = { action = "attach", scope = "subagents.runs" } end
        keys[#keys + 1] = { "f1", "keys" }
        return keys
      end,
      layout = compose("root", {
        default = ui.vbox({ { parts.list, height = "fit" }, { parts.preview, height = "fill" } }), parts = parts,
        required = { "list", "preview" },
        data = { selected = list:selected(), focus = "list" },
      }),
      focus = list:win(),
      scope = "subagents",
      actions = {
        stop = stop,
        switch_pane = function()
          if pane.win:focused() then list:win():focus() else pane.win:focus() end
        end,
      },
      on_submit = function(dialog)
        local run = list:selected()
        if run then show_transcript(dialog, parent_id, run) end
      end,
      on_show = function() return smelt.timer.every(250, refresh) end,
      on_close = pane.close,
    })
    browser:wait()
  end)
end

if smelt.frontend.is_interactive() then
  smelt.cmd.register("subagents", M.open, { description = "Inspect agents and their live read-only transcripts", busy = "run" })
end
return M
