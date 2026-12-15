-- /diff and `smelt diff`: a Git status, branch review and history viewer.
--
-- The viewer owns the windows, the layout, the header and the keys. Each
-- view (`status`, `list`) owns its state, so switching views only swaps the
-- layout. A serial worker runs every Git change and then loads one fresh
-- snapshot; nothing reloads on its own, `r` refreshes.
--
-- Window events report only what the user does, and reach Lua before any
-- key binding, task step or timer runs. Handlers read the panes as they are,
-- so a burst of keys lands where the last key leaves it.

local declare = smelt.ui.declare
local HEADER, SIDEBAR = declare("diff.header"), declare("diff.sidebar")
local compose = smelt.ui.composer("diff", { root = { "list", "preview" } }, "overlay")

-- A view: Status (see `status`), or Branch or History (see `list`).
---@class smelt.diff_viewer.View
---@field name "status"|"branch"|"history"
---@field focus "files"|"preview" The pane that has focus, or had it last.
---@field sidebar smelt.win.Win
---@field sidebar_buf smelt.buf.Buf
---@field preview smelt.win.Win The patch pane (see `preview`).
---@field preview_buf smelt.buf.Buf
---@field preview_task smelt.Slot Loads comparisons for the patch pane.
---@field near smelt.Nearby Patches kept around the selection (see `preview`).
---@field info? smelt.win.Win A list's commit message pane.
---@field info_buf? smelt.buf.Buf
---@field stale? boolean The last refresh failed, so the view shows an older snapshot.
---@field files fun(self): smelt.diff_viewer.Files? The file set its sidebar shows, if any (see `tree`).
---@field select fun(self) Show what the sidebar cursor is on.
---@field show_row fun(self, row: integer, from_top?: boolean) Show sidebar row `row`; a file from its start when `from_top`.
---@field step fun(self, delta: integer) Show the next or previous file or entry.
---@field activate fun(self) Enter on a row that is not part of a file set.
---@field back fun(self) Return to the list from a commit's files.
---@field enter fun(self) The view becomes the shown one.
---@field resized fun(self) Its sidebar changed width.
---@field identity fun(self, row: integer): string? What row `row` names, for copying.
---@field caption fun(self): string? The header caption.
---@field stop fun(self) Cancel what loads.

local Header = require("smelt.diff_viewer.header")
local List = require("smelt.diff_viewer.list")
local Status = require("smelt.diff_viewer.status")
local Worker = require("smelt.diff_viewer.worker")
local preview = require("smelt.diff_viewer.preview")
local repository = require("smelt.diff_viewer.repository")
local tree = require("smelt.diff_viewer.tree")
local util = require("smelt.diff_viewer.util")

local ui = smelt.ui

local VIEWS = { "status", "branch", "history" }
local TABS = {
  { name = "status", title = "Status" },
  { name = "branch", title = "Branch" },
  { name = "history", title = "History" },
}
-- Below this width the two panes cannot both fit, so one shows at a time.
local SINGLE_PANE_WIDTH = 72

local M = {}
local active

-- One overlay, with independent Git workers, views and selections per checkout.
local Workspace = {}
Workspace.__index = Workspace

function Workspace:close()
  if self.closed then return end
  self.closed = true
  if active == self then active = nil end
  for _, viewer in pairs(self.viewers) do viewer:cleanup() end
  if self.bar then self.bar:close() end
  if self.overlay then self.overlay:close() end
end

function Workspace:cycle(step)
  if #self.repositories < 2 then return end
  self:select((self.index - 1 + step) % #self.repositories + 1)
end

function Workspace:render_bar()
  if not self.bar then return end
  local spans, x = {}, 0
  self.ranges = {}
  for index, repo in ipairs(self.repositories) do
    local text = " " .. repo.label:gsub("%c", " ") .. " "
    spans[index] = { text = text, style = index == self.index and { fg = "SmeltAccent", bold = true } or { dim = true } }
    x = x + smelt.text.width(text)
    self.ranges[index] = x
  end
  self.bar_buf:set_lines({ spans })
end

local Viewer = {}
Viewer.__index = Viewer

local function window(name, o)
  local buf = smelt.buf.new()
  o.name = "smelt.diff." .. name
  o.wrap = false
  return smelt.win.new(buf, o), buf
end

function Viewer:current()
  return self.views[self.current_name]
end

function Viewer:render_header()
  self.header:render()
end

function Viewer:flash(text, kind)
  self.header:flash(text, kind)
end

-- Ask `text` in the header. Any viewer action but closing cancels it.
function Viewer:ask(text, choices)
  local v = self:current()
  self.header:ask(text, choices, { v.sidebar, v.preview })
end

function Viewer:leave_visual(v)
  if (v.focus == "files" and v.sidebar or v.preview):selection() then smelt.vim.set_mode("normal") end
end

function Viewer:cleanup()
  if self.closed then return end
  self.closed = true
  self.worker:close()
  self.header:close()
  for _, v in pairs(self.views) do
    v:stop()
    v.sidebar:close()
    v.preview:close()
    if v.info then v.info:close() end
  end
  self.input:close()
  self.header_win:close()
end

function Viewer:close()
  self.workspace:close()
end

-- End the viewer because it cannot run at all, saying why.
function Viewer:fail(reason)
  self.surface:fail(reason)
  self:close()
end

-- ── panes ──────────────────────────────────────────────────────────────

-- The sidebar follows the file the preview reads while the preview has focus.
function Viewer:follow(v)
  local files = v:files()
  if self.closed or not files or v.focus ~= "preview" or v.press then return end
  tree.follow(v, files)
end

function Viewer:focus_pane(v, pane)
  v.focus = pane
  if self.workspace.current ~= self then return end
  if self.single_pane and v == self:current() then self:render() end
  if pane == "preview" then
    v.preview:focus()
    self:follow(v)
  else
    v.sidebar:focus()
  end
end

-- Enter on a sidebar row: toggle a folder, read a file or commit, or open
-- a list entry.
function Viewer:activate(v)
  local files = v:files()
  if not files then
    v:activate()
    return
  end
  local row = v.sidebar:cursor() or 1
  local node = files.tree:node(row)
  if not node then return end
  if node.children then
    tree.toggle(v, files, row)
  elseif node.index or node.commit then
    self:focus_pane(v, "preview")
  end
end

function Viewer:collapse(v)
  local files = v:files()
  if not files then return end
  local row = v.sidebar:cursor() or 1
  local node = files.tree:node(row)
  if node and node.children and node.expanded then
    tree.toggle(v, files, row)
  elseif node and node.parent then
    v.sidebar:set_cursor(node.parent)
    v:select()
  else
    v:back()
  end
end

function Viewer:expand(v)
  local files = v:files()
  local row = v.sidebar:cursor() or 1
  local node = files and files.tree:node(row)
  if node and node.children and not node.expanded then
    tree.toggle(v, files, row)
  elseif node and node.children then
    v.sidebar:set_cursor(row + 1)
    v:select()
  else
    self:activate(v)
  end
end

function Viewer:hunk(forward)
  local v = self:current()
  if not v.shown_diff then return end
  local row = v.shown_diff:hunk(v.preview:cursor() or 1, forward)
  if not row then return end
  v.preview:set_scroll(row)
  v.preview:set_cursor(row)
  self:focus_pane(v, "preview")
end

function Viewer:fold(v)
  if not v.shown_diff then return end
  local row = v.shown_diff:toggle_fold(v.preview:cursor() or 1)
  if not row then return end
  v.preview:set_scroll(row)
  v.preview:set_cursor(row)
  self:follow(v)
end

-- Copy what identifies the rows under the cursor or selection: file paths,
-- or full commit ids with subjects. Vim `y` copies rows as shown.
function Viewer:copy()
  local v = self:current()
  local selection = v.focus == "files" and v.sidebar:selection()
  local from = selection and selection.first or (v.sidebar:cursor() or 1)
  local to = selection and selection.last or from
  local lines = {}
  for row = from, to do
    lines[#lines + 1] = v:identity(row)
  end
  self:leave_visual(v)
  if #lines == 0 then return end
  smelt.clipboard.write(table.concat(lines, "\n"))
  self:flash("Copied " .. #lines .. (#lines == 1 and " line" or " lines"), "info")
end

-- ── repository ─────────────────────────────────────────────────────────

-- Every view reads the same repository: the status reloads after the work
-- in progress, the shown list now, the other lists when next shown.
function Viewer:reload_lists()
  local current = self:current()
  for _, name in ipairs({ "branch", "history" }) do
    local v = self.views[name]
    v:reload(v == current)
  end
end

-- Show the line totals of commits `ids` with `show(totals)`, a table by
-- commit ID: the known ones at once, the others once `slot` loads them.
-- Totals only decorate rows, so a failed load shows nothing.
function Viewer:load_stats(slot, ids, show)
  local stats, known, missing = self.stats, {}, {}
  for _, id in ipairs(ids) do
    if stats[id] then known[id] = stats[id] else missing[#missing + 1] = id end
  end
  if next(known) then show(known) end
  if #missing == 0 then return end
  slot:run(nil, function()
    return smelt.git.stats({ cwd = self.cwd, commits = missing, paths = self.paths })
  end, function(result)
    if not result then return end
    for id, totals in pairs(result) do stats[id] = totals end
    show(result)
  end)
end

function Viewer:refresh()
  self.worker:refresh()
  self:reload_lists()
end

function Viewer:loaded(snapshot, err, refs)
  self.views.status:snapshot_loaded(snapshot, err)
  if refs and not self.closed then self:reload_lists() end
end

-- Report a failed job, or a Lua error. The dropped jobs come before Git's
-- reason, which a narrow header may cut.
function Viewer:failed(job, err, dropped)
  if job and job.failed and job.failed(err) then return end
  local text = job and (job.verb .. " failed") or "Failed"
  if dropped > 0 then text = text .. ", " .. dropped .. " queued dropped" end
  self:flash(text .. ": " .. util.summary(err), "error")
end

function Viewer:change(action)
  if self.current_name == "status" then self.views.status:change(action) end
end

function Viewer:push()
  local t = self.views.status.tracking
  if not t then return end
  if not t.branch then
    self:flash("Detached HEAD: check out a branch to push", "error")
    return
  end
  self.worker:run(repository.push(self, t.branch, t.upstream, false))
end

-- ── header and layout ──────────────────────────────────────────────────

function Viewer:caption()
  local v = self:current()
  local busy = self.worker:label()
  if busy then return busy, "Comment" end
  if v.stale then return "stale - r refresh", "ErrorMsg" end
  local text = v:caption()
  if self.scope then text = text and (text .. "  " .. self.scope) or self.scope end
  return text, "Comment"
end

-- The column of the split divider within the header, when both panes show.
function Viewer:divider_column()
  if self.workspace.bar then return nil end
  local v = self:current()
  local files, detail, top = v.sidebar:rect(), (v.info or v.preview):rect(), self.header_win:rect()
  if not (files and detail and top) then return nil end
  local column = files.x + files.width
  if detail.x ~= column + 1 then return nil end
  return column - top.x
end

function Viewer:narrow()
  return self.surface:width() < SINGLE_PANE_WIDTH
end

function Viewer:layout()
  local v = self:current()
  local files = ui.vbox({
    { ui.leaf(v.sidebar), height = "fill" },
    { ui.slot(SIDEBAR, { data = self.current_name }), height = "fit" },
  })
  local detail = ui.leaf(v.preview)
  if v.info then
    detail = ui.vbox({
      { ui.leaf(v.info), height = 3 },
      { ui.frame(detail, { border = { top = "Comment" } }), height = "fill" },
    })
  end
  local focus = v.focus == "files" and "list" or "preview"
  local parts = { list = files, preview = detail }
  local body = compose("root", {
    default = self.single_pane and parts[focus] or self.split:layout(files, detail), parts = parts,
    required = self.single_pane and { focus } or { "list", "preview" },
    data = { view = self.current_name, base = self.base, head = self.head, paths = self.paths,
      width = self.surface:width(), compact = self.single_pane, focus = focus },
  })
  if not self.query then return body end
  return ui.vbox({
    { body, height = "fill" },
    { ui.frame(ui.leaf(self.input), { border = { top = "Comment" },
      title = smelt.ui.title(self.query == "base" and " comparison base " or " revision ") }), height = 2 },
  })
end

function Viewer:render()
  if not self.closed and self.workspace.current == self then self.workspace:render() end
end

function Workspace:render()
  local viewer = self.current
  local content = viewer:layout()
  if self.bar then
    content = ui.vbox({
      { ui.frame(ui.leaf(self.bar), { border = { bottom = "Comment" } }), height = 2 },
      { content, height = "fill" },
    })
  end
  if not self.opts.standalone then
    content = ui.frame(content, { border = { left = "Comment", right = "Comment", bottom = "Comment" } })
  end
  local layout = ui.vbox({
    { ui.leaf(viewer.header_win), height = 1 },
    { ui.slot(HEADER, { data = viewer.current_name }), height = "fit" },
    { content, height = "fill" },
  })
  if self.overlay then return self.overlay:set_layout(layout) end
  local actions = {}
  for name in pairs(viewer.actions) do
    actions[name] = function() self.current.actions[name]() end
  end
  actions.next_repo = function() self:cycle(1) end
  actions.prev_repo = function() self:cycle(-1) end
  self.overlay = self.surface:overlay({ name = "smelt.diff", layout = layout, scope = "diff", actions = actions })
end

function Viewer:switch_view(name)
  if name == self.current_name then return end
  self.header:dismiss()
  self.query = nil
  self.current_name = name
  local v = self:current()
  self:render()
  self:render_header()
  v:enter()
  self:focus_pane(v, v.focus)
end

function Viewer:cycle_view(step)
  for index, name in ipairs(VIEWS) do
    if name == self.current_name then
      self:switch_view(VIEWS[(index - 1 + step) % #VIEWS + 1])
      return
    end
  end
end

-- ── revision and base input ────────────────────────────────────────────

function Viewer:edit_query(purpose)
  self.query = purpose
  self.query_input:set_text(purpose == "base" and (self.views.branch.base or self.base or "") or "")
  self.input:configure({
    placeholder = purpose == "base" and "Comparison base (Enter)" or "Commit ID or revision (Enter)",
  })
  self:render()
  self.input:focus()
end

function Viewer:close_query()
  self.query = nil
  self.query_input:set_text("")
  self:render()
  local v = self:current()
  self:focus_pane(v, v.focus)
end

function Viewer:submit_query()
  local value = self.query_input:text():match("^%s*(.-)%s*$")
  if value == "" then return end
  local purpose = self.query
  self:close_query()
  if purpose == "base" then
    local branch = self.views.branch
    self.base, branch.base = value, value
    branch:reload(true)
    self:switch_view("branch")
  else
    self:switch_view("history")
    self.views.history:show_revision(value)
  end
end

-- ── wiring ─────────────────────────────────────────────────────────────

function Viewer:wire_view(v)
  local cleanup = function() self.workspace:close() end
  v.sidebar:on("close", cleanup)
  v.preview:on("close", cleanup)
  v.sidebar:on("cursor_moved", function()
    -- A question is about the old selection.
    self.header:dismiss()
    v:select()
  end)
  v.sidebar:on("focus", function() v.focus = "files" end)
  v.preview:on("focus", function()
    v.focus = "preview"
    self:follow(v)
  end)
  v.preview:on("scrolled", function() self:follow(v) end)
  v.preview:on("cursor_moved", function() self:follow(v) end)
  v.sidebar:scope("diff.files", {
    open = function() self:activate(v) end,
    collapse = function() self:collapse(v) end,
    expand = function() self:expand(v) end,
  })
  v.preview:scope("diff.preview", {
    fold = function() self:fold(v) end,
    pan_left = function() v.preview:pan(-4) end,
    pan_right = function() v.preview:pan(4) end,
  })
  -- A folder click toggles it when released on the same row.
  local function pointer_row(event)
    local rect, scroll = v.sidebar:rect(), v.sidebar:scroll()
    if not rect or not scroll then return end
    if event.x < 0 or event.y < 0 or event.x >= rect.width or event.y >= rect.height then return end
    return scroll.top + event.y
  end
  v.sidebar:on("press", function(event)
    v.press = nil
    local files = v:files()
    local row = event.button == "left" and files and pointer_row(event)
    local node = row and files.tree:node(row)
    if node and node.children then v.press = { tree = files.tree, row = row } end
    -- Clicking a file or commit shows it from the top, even when selected.
    if node and (node.index or node.commit) then v:show_row(row, true) end
  end)
  v.sidebar:on("release", function(event)
    local press = v.press
    v.press = nil
    local files = v:files()
    if press and files and press.tree == files.tree and pointer_row(event) == press.row then
      tree.toggle(v, files, press.row)
    end
  end)
  v.sidebar:on("resized", function()
    -- Labels are cut to the width.
    v:resized()
    -- A dragged split moves the divider joint in the header line.
    if v == self:current() then self:render_header() end
  end)
end

function Viewer:wire()
  for _, v in pairs(self.views) do self:wire_view(v) end
  local header = self.header_win
  header:on("press", function(event)
    if event.button ~= "left" then return end
    local name = self.header:tab_at(event.x)
    if name then self:switch_view(name) end
  end)
  header:on("resized", function()
    self.single_pane = self:narrow()
    self:render()
    self:render_header()
  end)
  -- Unhandled dismiss chords close the overlay through its first leaf.
  header:on("dismiss", function() self:close() end)
  self.input:key("enter", function() self:submit_query() end)
  self.input:key("esc", function() self:close_query() end)

  -- Every action but closing cancels a pending question first.
  local function action(fn)
    return function()
      self.header:dismiss()
      fn()
    end
  end
  self.actions = {
    status = action(function() self:switch_view("status") end),
    branch = action(function() self:switch_view("branch") end),
    history = action(function() self:switch_view("history") end),
    switch_pane = action(function()
      local v = self:current()
      self:focus_pane(v, v.focus == "files" and "preview" or "files")
    end),
    -- Questions, inputs and Vim's visual or pending state take Esc first.
    close = function() self:close() end,
    refresh = action(function() self:refresh() end),
    stage = action(function() self:change("stage") end),
    unstage = action(function() self:change("unstage") end),
    toggle_stage = action(function() self:change("toggle") end),
    discard = action(function() self:change("discard") end),
    commit = action(function() self.worker:run(repository.commit(self, false)) end),
    amend = action(function() self.worker:run(repository.commit(self, true)) end),
    push = action(function() self:push() end),
    pull = action(function() self.worker:run(repository.pull(self)) end),
    fetch = action(function() self.worker:run(repository.fetch(self)) end),
    copy = action(function() self:copy() end),
    commits = action(function()
      local v = self:current()
      v:back()
    end),
    next_view = action(function() self:cycle_view(1) end),
    prev_view = action(function() self:cycle_view(-1) end),
    revision = action(function() self:edit_query("revision") end),
    base = action(function() self:edit_query("base") end),
    next_file = action(function() self:current():step(1) end),
    prev_file = action(function() self:current():step(-1) end),
    next_hunk = action(function() self:hunk(true) end),
    prev_hunk = action(function() self:hunk(false) end),
  }
end

-- ── start ──────────────────────────────────────────────────────────────

-- `opts.view` is the view to start in, `opts.base` the branch view's
-- comparison base and `opts.head` the ref it reviews instead of HEAD.
-- `opts.revision` shows one revision in the history view. `opts.paths`
-- limits every view to those Git pathspecs. `opts.standalone` fills the
-- terminal for `smelt diff`.
function M.open(opts)
  opts = opts or {}
  if active then active:close() end
  local workspace = setmetatable({
    opts = opts, repositories = opts.repositories or {}, viewers = {},
    surface = require("smelt.surface").new("diff", opts.standalone, { width = "94%", height = "85%" }),
  }, Workspace)
  active = workspace
  if #workspace.repositories > 1 then
    workspace.bar, workspace.bar_buf = window("repositories", { surface = "inert", scrollbar = false, pad_left = 0 })
    workspace.bar:on("press", function(event)
      if event.button ~= "left" then return end
      for i, edge in ipairs(workspace.ranges) do
        if event.x < edge then workspace:select(i); return end
      end
    end)
  end
  workspace:select(1)
end

function Workspace:select(index)
  if self.closed or self.index == index then return end
  if self.current then
    self.current.header:dismiss()
    self.current:leave_visual(self.current:current())
  end
  self.index = index
  self:render_bar()
  local viewer = self.viewers[index]
  if not viewer then
    viewer = setmetatable({ workspace = self }, Viewer)
    self.viewers[index], self.current = viewer, viewer
    viewer:open(self.opts, self.repositories[index])
    return
  end
  self.current = viewer
  viewer.single_pane = viewer:narrow()
  viewer:render()
  viewer:render_header()
  viewer:focus_pane(viewer:current(), viewer:current().focus)
end

function Viewer:open(opts, repo)
  -- Named windows are reused by the host. Keep each checkout's buffers separate.
  local index = self.workspace.index
  local prefix = index == 1 and "" or ("repo" .. index .. ".")
  local function pane(name, options) return window(prefix .. name, options) end
  self.cwd = repo and not repo.active and repo.root or opts.cwd or smelt.os.cwd()
  self.surface = self.workspace.surface
  self.standalone = self.surface.standalone
  self.current_name = opts.view or "status"
  self.base, self.head = opts.base, opts.head
  self.paths = opts.paths or {}
  self.scope = #self.paths > 0 and ("-- " .. table.concat(self.paths, " ")) or nil
  -- Line totals by commit ID, shared by the views. They never change.
  self.stats = {}
  self.split = ui.split("horizontal", { key = "diff", size = 42, min_first = 26, min_second = 32 })

  self.views = {}
  for _, name in ipairs(VIEWS) do
    local v = { name = name, focus = "files" }
    v.sidebar, v.sidebar_buf = pane(name .. ".files", {
      surface = "readonly_text", vim_enabled = true, hide_cursor = true, cursor_line = true,
      scrollbar = true, pad_left = 1, pad_right = 1,
    })
    -- Scrolling past the end lets every file, the last one too, start at
    -- the top of the preview.
    v.preview, v.preview_buf = pane(name .. ".preview", {
      surface = "readonly_text", vim_enabled = true, scrollbar = true, pad_left = 1, pad_right = 1,
      scroll_past_end = true,
    })
    preview.attach(v)
    if name == "status" then
      Status.attach(self, v)
    else
      v.info, v.info_buf = pane(name .. ".commit", { surface = "readonly_text", pad_left = 1, scrollbar = true })
      List.attach(self, v)
    end
    self.views[name] = v
  end
  -- Filling the terminal, the header is a status line; in an overlay it is
  -- the frame's top edge.
  self.header_win, self.header_buf = pane("header", {
    surface = "inert", pad_left = 0, pad_right = 0, scrollbar = false,
    style = self.standalone and { bg = "SmeltStatusBg" } or nil,
  })
  self.query_input = smelt.input.new({
    name = "smelt.diff." .. prefix .. "revision", vim_enabled = false, pad_left = 1,
    placeholder = "Commit ID or revision (Enter)",
  })
  self.input = self.query_input:win()
  self.header = Header.new({
    win = self.header_win, buf = self.header_buf, standalone = self.standalone, tabs = TABS,
    current = function() return self.current_name end,
    caption = function() return self:caption() end,
    -- The stale marker leads, so a long message cannot truncate it away.
    message_prefix = function() return self:current().stale and "stale · " or nil end,
    divider = function() return self:divider_column() end,
  })
  self.worker = Worker.new({
    load = function() return smelt.git.diff({ cwd = self.cwd, paths = self.paths }) end,
    loaded = function(snapshot, err, refs) self:loaded(snapshot, err, refs) end,
    failed = function(job, err, dropped) self:failed(job, err, dropped) end,
    changed = function() self:render_header() end,
  })
  self:wire()

  for _, name in ipairs({ "branch", "history" }) do
    local v = self.views[name]
    v:render()
    v.info_buf:set_lines({ "" })
  end
  self.single_pane = self:narrow()
  self:render()
  self:render_header()
  local current = self:current()
  self:focus_pane(current, "files")
  if opts.revision then self.views.history:show_revision(opts.revision) end
  self.worker:refresh()
  if not opts.revision then current:enter() end
end

return M
