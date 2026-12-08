-- The Branch and History views of /diff: a list of commits, with the patch
-- and message of the one under the cursor. Enter opens a commit's files in
-- the sidebar; Backspace returns to the list.
--
-- Selecting is idempotent: the preview loads a commit only when it neither
-- shows nor loads it, and the last loaded patch is kept, so returning to it
-- costs nothing.

local preview = require("smelt.diff_viewer.preview")
local tree = require("smelt.diff_viewer.tree")
local util = require("smelt.diff_viewer.util")
local display = util.display

---@class smelt.diff_viewer.List: smelt.diff_viewer.View
---@field commits smelt.git.Commit[] The loaded commits, newest first.
---@field entries table[] What each sidebar row stands for: a commit, the combined changes, or more.
---@field opened? smelt.diff_viewer.Files The commit whose files the sidebar shows.
---@field page_task smelt.diff_viewer.Slot Loads commits; its info labels the header.
---@field stats_task smelt.diff_viewer.Slot Loads line totals.
local List = {}
List.__index = List

-- Make the view table `v` of `viewer` a list view.
function List.attach(viewer, v)
  v.viewer = viewer
  v.commits, v.entries = {}, {}
  -- The page load, labelled for the header, and the totals load.
  v.page_task, v.stats_task = util.slot(), util.slot()
  return setmetatable(v, List)
end

-- The file set the sidebar shows: the opened commit's files, if any.
function List:files()
  return self.opened
end

function List:caption()
  return self.page_task:info() or self.title
end

-- One list row: a dim prefix, a label cut to fit, then its line totals
-- once they are known.
local function list_row(prefix, label, style, totals, width)
  local counts = {}
  if totals then
    if totals.additions > 0 then counts[#counts + 1] = { text = " +" .. totals.additions, style = "SmeltDiffAddCount" } end
    if totals.deletions > 0 then counts[#counts + 1] = { text = " -" .. totals.deletions, style = "SmeltDiffDeleteCount" } end
    if totals.binary then
      counts[#counts + 1] = { text = " binary", style = "Comment" }
    elseif #counts == 0 then
      counts[1] = { text = " empty", style = "Comment" }
    end
  end
  local room = width - smelt.text.width(prefix)
  for _, count in ipairs(counts) do room = room - #count.text end
  local row = { { text = prefix, style = "Comment" },
    { text = smelt.text.truncate_cells(label, math.max(1, room)), style = style } }
  for _, count in ipairs(counts) do row[#row + 1] = count end
  return row
end

function List:empty_text()
  if self.error then return self.error end
  if not self.loaded then return "Loading" end
  if self.name == "branch" then return "Up to date with " .. display(self.base or "the base") end
  return "No commits"
end

function List:render()
  local stats = self.viewer.stats
  self.entries = {}
  local rows = {}
  local width = self.sidebar:content_width() or 38
  if self.name == "branch" and self.head and #self.commits > 0 then
    self.entries[1] = { combined = true }
    rows[1] = list_row("", "Combined changes vs " .. display(self.base), "SmeltAccent", self.totals, width)
  end
  for _, entry in ipairs(self.commits) do
    self.entries[#self.entries + 1] = entry
    rows[#rows + 1] = list_row(entry.id:sub(1, 7) .. " ", display(entry.subject), nil, stats[entry.id], width)
  end
  if self.more then
    self.entries[#self.entries + 1] = { more = true }
    rows[#rows + 1] = { { text = "Load older commits (Enter)", style = "Comment" } }
  end
  if #rows == 0 then rows[1] = { { text = self:empty_text(), style = "Comment" } } end
  self.sidebar:document(nil)
  self.sidebar_buf:styled(rows)
end

-- Draw the list again where it stands, such as when totals arrive.
function List:redraw()
  if self.opened or not self.loaded then return end
  local row = self.sidebar:cursor() or 0
  local top = (self.sidebar:scroll() or {}).top or 0
  self:render()
  self.sidebar:scroll(top)
  self.sidebar:cursor(row)
end

-- Totals need a diff of every commit, so they load after the list.
function List:load_stats()
  local viewer, stats = self.viewer, self.viewer.stats
  local ids = {}
  for _, entry in ipairs(self.commits) do
    if not stats[entry.id] then ids[#ids + 1] = entry.id end
  end
  if #ids == 0 then return end
  self.stats_task:run(nil, function()
    return smelt.git.stats({ cwd = viewer.cwd, commits = ids, paths = viewer.paths })
  end, function(result)
    -- Totals only decorate the list, which stays usable without them.
    if not result then return end
    for id, totals in pairs(result) do stats[id] = totals end
    self:redraw()
  end)
end

-- The preview key and `smelt.git.diff` target of a list entry, if any.
function List:target(entry)
  if not entry or entry.more then return end
  if entry.combined then
    return "combined " .. (self.base_id or "") .. "..." .. self.head, self.head, self.base_id
  end
  return entry.id, entry.id
end

function List:entry_info(entry)
  if entry.combined then
    local count = #self.commits .. (self.more and "+ commits" or (#self.commits == 1 and " commit" or " commits"))
    local head = self.viewer.head
    return { (head and display(head) or "Branch") .. " changes vs " .. display(self.base), "Committed changes only",
      count }
  end
  local lines = { entry.id:sub(1, 8) .. " | " .. display(entry.author) .. " | " .. display(entry.age) }
  for line in (entry.message .. "\n"):gmatch("(.-)\n") do lines[#lines + 1] = display(line) end
  return lines
end

function List:show_entry(key, diff)
  if diff:file_count() > 0 then
    preview.show_diff(self, diff, key)
  else
    preview.notice(self, "No changes", nil, key)
  end
end

-- Show file row `row` of the opened commit. `from_top` shows a file from
-- its start even when the preview reads it.
function List:show_row(row, from_top)
  local files = self.opened
  local node = files and files.tree:node(row)
  if not node then return end
  files.row = row
  if not node.index then return end
  if from_top then preview.show_file(self, files, node.index) else tree.select_file(self, files, node.index) end
end

-- Show what the sidebar cursor is on: a file of the opened commit, or a
-- list entry with its message and patch.
function List:select()
  if self.opened then
    self:show_row(tree.cursor_row(self, self.opened))
    return
  end
  local viewer = self.viewer
  local row = self.sidebar:cursor() or 0
  self.row = row
  local entry = self.entries[row + 1]
  local key, revision, base_id = self:target(entry)
  if key and preview.has(self, key) then return end
  if not key then
    self.title = nil
    self.info_buf:lines({ "" })
    preview.notice(self, entry and "Older commits" or self:empty_text(), entry and "Enter load" or nil)
    viewer:render_header()
    return
  end
  local head = viewer.head
  self.title = entry.combined and (display(self.base) .. "..." .. (head and display(head) or self.head:sub(1, 8)))
    or (entry.id:sub(1, 8) .. " - first parent")
  self.info_buf:lines(self:entry_info(entry))
  self.info:scroll(0)
  viewer:render_header()
  local kept = self.kept
  if kept and kept.key == key then
    self:show_entry(key, kept.diff)
    return
  end
  local opts = { cwd = viewer.cwd, paths = viewer.paths, revision = revision, base = base_id }
  preview.load(self, key, opts, function(diff, err, loading)
    if not diff then
      preview.failed(self, err)
      return
    end
    self.kept = { key = key, diff = diff }
    if entry.combined then
      local additions, deletions, binary = diff:totals()
      self.totals = { additions = additions, deletions = deletions, binary = binary }
      self:redraw()
    end
    if loading.open and viewer:current() == self then
      self:open_files(diff)
    else
      self:show_entry(key, diff)
    end
  end)
end

-- Move the list cursor `delta` entries.
function List:step(delta)
  if self.opened then
    tree.step(self, self.opened, delta)
    return
  end
  local row = math.max(0, math.min(#self.entries - 1, (self.sidebar:cursor() or 0) + delta))
  self.sidebar:cursor(row)
  self:select()
end

-- Load the list from the start, or its next page when `append`. A reload
-- closes the opened commit `closing` once the new list is ready, so the
-- shown tree stays usable until then.
function List:load(append, closing)
  if self.page_task:info() then return end
  local viewer = self.viewer
  local branch = self.name == "branch"
  local query = { cwd = viewer.cwd, branch = branch,
    base = append and self.base_id or (branch and viewer.base or nil),
    head = append and self.head or (branch and viewer.head or nil), skip = append and #self.commits or 0,
    paths = viewer.paths }
  self.page_task:run("loading commits", function() return smelt.git.history(query) end, function(page, err)
    self:page_loaded(page, err, append, closing)
  end)
  viewer:render_header()
end

-- Show a loaded page of `load`, or why it failed.
function List:page_loaded(page, err, append, closing)
  local viewer = self.viewer
  if not page then
    if append or self.opened then
      viewer:flash("History load failed: " .. util.summary(err), "error")
      return
    end
    self.loaded, self.error, self.commits, self.head, self.more = true, util.summary(err), {}, nil, false
    self:render()
    self.sidebar:cursor(0)
    self.title = nil
    self.info_buf:lines({ "History unavailable" })
    preview.notice(self, self.error, self.name == "branch" and "alt-b base  r retry" or "r retry")
    viewer:render_header()
    return
  end
  self.loaded, self.error = true, nil
  if not append then self.commits, self.totals = {}, nil end
  for _, entry in ipairs(page.commits) do self.commits[#self.commits + 1] = entry end
  self.head, self.more, self.base_id = page.head, page.more, page.base_id
  if not append and page.base then self.base = page.base end
  if closing and self.opened == closing then self.opened = nil end
  if not self.opened then
    local row = self.sidebar:cursor() or 0
    self:render()
    self.sidebar:cursor(append and math.min(row, #self.entries - 1) or 0)
    self:select()
  end
  viewer:render_header()
  self:load_stats()
end

-- Cancel what loads for the view.
function List:stop()
  self.page_task:cancel()
  self.stats_task:cancel()
  preview.cancel(self)
end

-- Load the list again: now when `now`, else when it is next shown.
function List:reload(now)
  self:stop()
  self.loaded = false
  if now then self:load(false, self.opened) end
end

-- Show the files of a commit in the sidebar.
function List:open_files(diff)
  if not self.opened then self.list_top = (self.sidebar:scroll() or {}).top or 0 end
  local files = { diff = diff, tree = diff:tree() }
  self.opened = files
  self.sidebar:document(files.tree:document())
  if diff:file_count() > 0 then
    tree.show(self, files, 1)
  else
    self.sidebar:cursor(0)
    preview.notice(self, "No changes", nil, files)
  end
  self.viewer:focus_pane(self, "files")
end

-- The view becomes the shown one: its list loads unless it did.
function List:enter()
  if not self.loaded then self:load(false) end
end

-- Labels are cut to the width.
function List:resized()
  self:redraw()
end

-- What row `row` identifies, for copying: a file path, or a commit ID and
-- subject.
function List:identity(row)
  if self.opened then return tree.identity(self.opened, row) end
  local entry = self.entries[row + 1]
  return entry and entry.id and (entry.id .. " " .. entry.subject)
end

-- Return from a commit's files to the list.
function List:back()
  if not self.opened then return end
  self.opened = nil
  self:enter()
  self:render()
  self.sidebar:scroll(self.list_top or 0)
  self.sidebar:cursor(self.row or 0)
  self:select()
  self.viewer:focus_pane(self, "files")
end

-- Open the files of `revision`, which need not be in the list.
function List:show_revision(revision)
  local viewer = self.viewer
  self.title = display(revision) .. " - first parent"
  self.info_buf:lines({ "Revision " .. display(revision), "Read-only commit review", "Backspace returns to commits" })
  viewer:render_header()
  local opts = { cwd = viewer.cwd, paths = viewer.paths, revision = revision }
  preview.load(self, "revision " .. revision, opts, function(diff, err)
    if diff then self:open_files(diff) else preview.failed(self, err) end
  end)
end

-- Enter on a list entry opens its files, once its patch has loaded.
function List:activate()
  local entry = self.entries[(self.sidebar:cursor() or 0) + 1]
  if not entry then return end
  if entry.more then
    self:load(true)
    return
  end
  local key = self:target(entry)
  local loading = preview.loading(self)
  if self.kept and self.kept.key == key then
    self:open_files(self.kept.diff)
  elseif loading and loading.key == key then
    loading.open = true
  end
end

return List
