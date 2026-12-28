-- The Status view of /diff: the working tree's unstaged and staged changes,
-- then the commits not yet pushed or pulled. Staging, unstaging and
-- discarding run as worker jobs on the snapshot the user sees; the view
-- changes only when the next snapshot loads, on `r` or after a job.
--
-- The view is its own file set (see `tree`): `diff`, `tree`, `file`, `row`.

local preview = require("smelt.diff_viewer.preview")
local slot = require("smelt.slot")
local tree = require("smelt.diff_viewer.tree")
local util = require("smelt.diff_viewer.util")
local glyphs = require("smelt.chrome.glyphs")
local display = require("smelt.widgets.spans").display

---@class smelt.diff_viewer.Status: smelt.diff_viewer.View, smelt.diff_viewer.Files
---@field tracking? smelt.git.Snapshot The branch and upstream of the shown snapshot.
---@field label? string The commit the preview shows, for the header.
---@field list_task smelt.Slot Lists the changed files while the first snapshot loads.
---@field stats_task smelt.Slot Loads line totals of the listed commits.
-- How much of a conflicted file is searched for markers.
local MARKER_BYTES = 4 * 1024 * 1024

local Status = {}
Status.__index = Status

-- Make the view table `v` of `viewer` a Status view.
function Status.attach(viewer, v)
  v.viewer = viewer
  v.list_task = slot.new()
  v.stats_task = slot.new()
  return setmetatable(v, Status)
end

-- The working tree or the files of an opened commit.
function Status:files()
  return self.opened or (self.tree and self)
end

function Status:caption()
  if self.label then return self.label end
  local t = self.tracking
  if not (t and (t.branch or t.head)) then return nil end
  local text = t.branch and display(t.branch) or ("detached " .. (t.head or "unborn"):sub(1, 8))
  if t.upstream then
    local g = glyphs
    text = text .. (t.ahead > 0 and (" " .. g.up .. t.ahead) or "") .. (t.behind > 0 and (" " .. g.down .. t.behind) or "")
      .. "  " .. display(t.upstream)
  end
  if t.operation then text = text .. " " .. glyphs.sep .. " " .. t.operation .. " in progress" end
  return text
end

-- The header caption names the commit the preview shows, if any.
function Status:set_label(text)
  if self.label == text then return end
  self.label = text
  self.viewer:render_header()
end

-- The `smelt.git.diff` options of `commit`.
function Status:commit_opts(commit)
  local viewer = self.viewer
  return { cwd = viewer.cwd, paths = viewer.paths, revision = commit.id }
end

-- Show the commit of sidebar row `row`.
function Status:show_commit(row, commit)
  self:set_label(commit.id:sub(1, 8) .. " " .. display(commit.subject))
  preview.load(self, commit.id, self:commit_opts(commit), function(diff, err, loading)
    if not diff then
      preview.failed(self, err)
      return
    end
    tree.show_commit(self, diff, loading)
    self:preload(row, diff)
  end)
end

-- Keep the patches of the commit of row `row`, which shows `diff`, and of
-- the commits on the rows next to it.
function Status:preload(row, diff)
  local targets = {}
  for r = row - 1, row + 1 do
    local node = self.tree:node(r)
    if node and node.commit then
      targets[#targets + 1] = { key = node.commit.id, opts = self:commit_opts(node.commit),
        value = r == row and diff or nil }
    end
  end
  self.near:keep(targets)
end

-- Show what sidebar `row` names: a file, a commit, or a heading or folder.
-- `from_top` shows a file from its start even when the preview reads it.
function Status:show_row(row, from_top)
  local node = tree.show_row(self, row, from_top)
  if not node or self.opened then return end
  if node.commit then
    self:show_commit(row, node.commit)
    return
  end
  self:set_label(nil)
  if node.index then return end
  if node.section == "unpushed" then
    preview.notice(self, "commits not on " .. display(self.tracking.upstream))
  elseif node.section == "unpulled" then
    preview.notice(self, "commits only on " .. display(self.tracking.upstream))
  elseif node.last < node.first then
    preview.notice(self, self.diff:file_count() == 0 and "working tree clean"
      or (node.section == "staged" and "nothing staged" or "everything is staged"))
  elseif self.shown ~= self or self.shown_diff ~= self.diff then
    -- A heading or folder keeps the reading position only in this patch.
    preview.show_file(self, self, node.first)
  end
end

-- Show what the sidebar cursor is on.
function Status:select()
  if not self.tree then return end
  self:show_row(tree.cursor_row(self, self:files()))
end

function Status:step(delta)
  if not self.tree then return end
  tree.step(self, self:files(), delta)
  if not self.opened then self:set_label(nil) end
end

-- What the sidebar cursor is on, in terms that survive a new snapshot.
function Status:selection()
  local node = self.tree and self.tree:node(self.sidebar:cursor() or 1)
  if not node then return {} end
  if node.index then return { file = node.index, diff = self.diff } end
  if node.commit then return { commit = node.commit.id } end
  return { group = true }
end

-- The file of `diff` that stands for file `index` of `old`: the same file in
-- the same section, else the nearest one after it there, else before it.
local function successor(diff, old, index)
  local function find(i)
    local file = old:file(i)
    return diff:find_file(file.section, file.key)
  end
  local found = find(index)
  if found then return found end
  local first, last = old:section_range(old:file(index).section)
  for i = index + 1, last do
    found = find(i)
    if found then return found end
  end
  for i = index - 1, first, -1 do
    found = find(i)
    if found then return found end
  end
end

-- The row of the shown tree with what row `row` of `old_tree`, a tree of
-- `old`, showed, if it is still there.
function Status:locate(old_tree, old, row)
  local node = old_tree:node(row)
  if not node then return nil end
  if node.commit then return self.tree:commit_row(node.commit.id) end
  if not node.index then return self.tree:restore_group(old_tree, row) end
  local file = old:file(node.index)
  local found = self.diff:find_file(file.section, file.key)
  return found and self.tree:visible_file_row(found)
end

-- Where the preview reads the shown patch: its file, and its cursor and top
-- rows carried over to `diff`, the next snapshot. Nil when it shows other
-- content.
function Status:reading(diff)
  local old = self.diff
  if not (old and self.shown == self and self.shown_diff == old) then return nil end
  local view = self.preview:scroll() or {}
  local cursor, top = self.preview:cursor() or 1, view.top or 1
  local at = old:file_at(math.max(cursor, top))
  if not at then return nil end
  local new_cursor, new_top = diff:restore(old, cursor, top)
  return { file = old:file(at), cursor = new_cursor, top = new_top, left = view.left or 0 }
end

-- The row of the new tree for `keep`, what the sidebar cursor was on at
-- row `row` of `old_tree`: the same commit, group or file, else the nearest
-- file of its section, else that section. Also returns the file the row
-- shows, if any.
function Status:place_cursor(keep, old_tree, row)
  local diff = self.diff
  local target, index
  if keep.commit then
    target = self.tree:commit_row(keep.commit)
  elseif keep.group then
    target = self.tree:restore_group(old_tree, row)
  elseif keep.file then
    index = successor(diff, keep.diff, keep.file)
  end
  if not target and not index then
    local section = keep.file and keep.diff:file(keep.file).section or "unstaged"
    local first, last = diff:section_range(section)
    if first <= last then index = first elseif diff:file_count() > 0 and not keep.file then index = 1 end
    if not index then target = self.tree:section_row(section) end
  end
  if index then target = self.tree:file_row(index, true) end
  return target or 1, index
end

-- Scroll the sidebar so its old top row, row `top` of `old_tree`, stays on
-- top and only the rows that changed move. When that would hide the cursor
-- row `row`, the cursor keeps its screen row `offset` instead.
function Status:keep_scroll(old_tree, old, top, offset, row)
  local height = (self.sidebar:rect() or {}).height or 1
  local first = self:locate(old_tree, old, top)
  if not first or row < first or row >= first + height then first = math.max(1, row - offset) end
  self.sidebar:set_scroll(first)
end

-- Show file `index`, or what sidebar row `row` names, in the new snapshot.
-- A heading or folder keeps showing the file the preview read in it, and
-- the same file keeps its reading position.
function Status:resume(reading, row, index)
  local shown = index
  if not shown and reading then
    local node = self.tree:node(row)
    local found = node and not node.commit and self.diff:find_file(reading.file.section, reading.file.key)
    if found and found >= node.first and found <= node.last then shown = found end
  end
  if not shown then
    self:show_row(row)
    return
  end
  self:set_label(nil)
  preview.show_file(self, self, shown)
  if not reading then return end
  local file = self.diff:file(shown)
  if file.section == reading.file.section and file.key == reading.file.key then
    if reading.top then self.preview:set_scroll(reading.top) end
    if reading.cursor then self.preview:set_cursor(reading.cursor) end
  end
  -- Reading on keeps the pan, as the patch columns stay where they were.
  self.preview:pan(reading.left)
end

-- List the changed files until the first snapshot has their patches.
function Status:load_list()
  local viewer = self.viewer
  self.list_task:run(nil, function()
    return smelt.git.diff({ cwd = viewer.cwd, paths = viewer.paths, patches = false })
  end, function(snapshot)
    -- The load of the patches reports a failure.
    if not snapshot then return end
    self:install(snapshot, true)
    viewer:render_header()
  end)
end

-- Show a new snapshot, which only lists files when `listed`. The sidebar
-- keeps what its cursor is on, and the preview keeps its reading position in
-- the file it reads.
function Status:install(snapshot, listed)
  local diff, old, old_tree = snapshot.diff, self.diff, self.tree
  self:restore_tree()
  local keep = self:selection()
  local row = self.sidebar:cursor() or 1
  local scroll = old_tree and self.sidebar:scroll()
  local reading = self:reading(diff)
  self.diff, self.tracking, self.stale, self.file = diff, snapshot, false, nil
  self.listed = listed or false
  self.tree = diff:tree(old_tree and old_tree:collapsed() or nil)
  self.sidebar:document(self.tree:document())
  local shown = self.tree
  self.viewer:load_stats(self.stats_task, shown:commits(), function(totals) shown:commit_totals(totals) end)
  local target, index = self:place_cursor(keep, old_tree, row)
  -- Scroll first: setting the scroll keeps the cursor on its screen row.
  if scroll then self:keep_scroll(old_tree, old, scroll.top, row - scroll.top, target) end
  self.sidebar:set_cursor(target)
  self.row = target
  self:resume(reading, target, index)
end

-- Show the result of a snapshot load.
function Status:snapshot_loaded(snapshot, err)
  local viewer = self.viewer
  self.list_task:cancel()
  if snapshot then
    self:install(snapshot)
  elseif not self.diff or self.listed then
    if viewer.standalone then
      viewer:fail("smelt diff: " .. util.summary(err))
      return
    end
    preview.notice(self, "load failed: " .. util.summary(err))
  else
    self.stale = true
    viewer:flash("refresh failed: " .. util.summary(err), "error")
  end
  viewer:render_header()
end

local LABELS = { stage = "staging", unstage = "unstaging", discard = "discarding" }

-- The job that applies `action` to files `first` to `last` of `diff`.
-- Queued right after the job for the files next to them, it joins that job,
-- so a burst of keys runs one Git command.
local function files_job(diff, verb, action, first, last)
  local job = { label = LABELS[verb], verb = verb }
  job.files = { diff = diff, verb = verb, action = action, first = first, last = last }
  function job.run()
    if action == "discard" then return smelt.git.discard(diff, { files = { first, last } }) end
    return smelt.git.stage(diff, { files = { first, last } }, action)
  end
  function job.merge(next)
    local o = next.files
    if not (o and o.diff == diff and o.verb == verb and o.action == action) then return nil end
    if o.first ~= last + 1 and o.last + 1 ~= first then return nil end
    return files_job(diff, verb, action, math.min(first, o.first), math.max(last, o.last))
  end
  return job
end

-- The job that applies `action` to the hunks of preview rows `first` to
-- `last` of `diff`.
local function hunks_job(diff, verb, action, first, last)
  return { label = LABELS[verb], verb = verb, run = function()
    if action == "discard" then return smelt.git.discard(diff, { rows = { first, last } }) end
    return smelt.git.stage(diff, { rows = { first, last } }, action)
  end }
end

-- The conflicted files from `first` to `last` that still hold conflict
-- markers, as display paths. Staging one tells Git that it is resolved.
function Status:unresolved(first, last)
  local paths = {}
  for index = first, last do
    local file = self.diff:file(index)
    local text = file.status == "U"
      and smelt.fs.read(self.tracking.root .. "/" .. file.key, { max_bytes = MARKER_BYTES })
    if text and ("\n" .. text):find("\n<<<<<<< ", 1, true) then paths[#paths + 1] = display(file.path) end
  end
  return paths
end

-- `s`, `u`, `-` and `X` change the files under the sidebar's cursor or
-- selection, or the hunks under the preview's, as fugitive does. The change
-- applies to the snapshot on screen; file changes move the cursor on to the
-- next file at once, so repeated keys walk the section in order.
function Status:change(action)
  if self.opened then return end
  local viewer = self.viewer
  local diff = self.diff
  if not diff then return end
  local first, last, section, rows
  if self.focus == "preview" then
    if self.shown ~= self then return end
    local selection = self.preview:selection()
    local cursor = self.preview:cursor() or 1
    rows = { first = selection and selection.first or cursor, last = selection and selection.last or cursor }
    first, last = diff:file_at(rows.first), diff:file_at(rows.last)
    if not first or not last then return end
    section = diff:file(first).section
  else
    local err
    first, last, section, err = tree.range(self, self)
    if err then
      viewer:flash(err, "error")
      return
    end
    if not first then return end
  end
  if (action == "stage" and section ~= "unstaged") or (action == "unstage" and section ~= "staged") then return end
  if action == "discard" and section ~= "unstaged" then
    viewer:flash("only unstaged changes can be discarded; unstage first", "error")
    return
  end
  local verb = action == "discard" and "discard" or (section == "unstaged" and "stage" or "unstage")
  local job = rows and hunks_job(diff, verb, action, rows.first, rows.last)
    or files_job(diff, verb, action, first, last)
  local function apply()
    if self.diff ~= diff then
      viewer:flash("changes were refreshed; select again", "error")
      return
    end
    viewer:leave_visual(self)
    if not rows then
      local lo, hi = diff:section_range(section)
      local next = last < hi and last + 1 or (first > lo and first - 1 or nil)
      if next then
        tree.show(self, self, next)
        self:set_label(nil)
      end
    end
    viewer.worker:run(job)
  end
  if verb == "stage" then
    local unresolved = self:unresolved(first, last)
    if #unresolved == 0 then
      apply()
      return
    end
    local what = #unresolved == 1 and unresolved[1] .. " still has" or #unresolved .. " files still have"
    viewer:ask(what .. " conflict markers, stage anyway?", { { key = "s", run = apply } })
  elseif verb == "discard" then
    local what
    if rows then
      what = "the selected hunks"
    else
      what = first == last and display(diff:file(first).path) or ((last - first + 1) .. " files")
    end
    viewer:ask("discard changes to " .. what .. "?", { { key = "y", run = apply } })
  else
    apply()
  end
end

-- What row `row` identifies, for copying: a file path or a commit.
function Status:identity(row)
  return self.tree and tree.identity(self:files(), row)
end

function Status:activate()
  if not self.tree then return end
  local row = self.sidebar:cursor() or 1
  local node = self.tree:node(row)
  if not node or not node.commit then return end
  self:show_row(row)
  tree.activate(self, node.commit.id)
end

function Status:restore_tree()
  if not self.opened then return end
  self.opened = nil
  self.sidebar:document(self.tree:document())
  self.sidebar:set_scroll(self.list_top)
  self.sidebar:set_cursor(self.row)
end

function Status:back()
  if not self.opened then return end
  self:restore_tree()
  self:select()
  self.viewer:focus_pane(self, "files")
  self.viewer:render_header()
end

function Status:enter() end
function Status:resized() end

function Status:stop()
  self.list_task:cancel()
  self.stats_task:cancel()
  preview.cancel(self)
end

return Status
