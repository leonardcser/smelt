-- Navigation of a file set in a /diff view: a diff whose tree the sidebar
-- shows and whose patch the preview shows.
--
-- Both panes show the same file. Window events report only the moves the
-- user makes, never the viewer's own, so each handler here reads both panes
-- and moves the other one only when they differ. Code that moves one pane
-- itself moves the other in the same step.

local preview = require("smelt.diff_viewer.preview")

---@class smelt.diff_viewer.Files
---@field diff smelt.diff.Diff
---@field tree smelt.diff.Tree The tree the sidebar shows for `diff`.
---@field listed? boolean `diff` only lists files; their patches still load.
---@field file? integer The file the preview last showed.
---@field row? integer The sidebar row the panes last showed.

local M = {}

-- The sidebar row the user moved to. Vim motions may land on the blank row
-- between sections; the cursor then steps over it, away from the row shown
-- before.
function M.cursor_row(v, files)
  local row = v.sidebar:cursor() or 1
  local last = files.tree:document():row_count()
  if not files.tree:node(row) and row > 1 and row < last then
    row = row + (row >= (files.row or 1) and 1 or -1)
    v.sidebar:set_cursor(row)
  end
  return row
end

-- Show a file row, preserving the reading position unless clicked.
-- Return the node so Status can handle its headings and commits.
function M.show_row(v, row, from_top)
  local files = v:files()
  local node = files and files.tree:node(row)
  if not node then return end
  files.row = row
  if node.index then
    if not from_top and preview.file(v, files) == node.index then
      files.file = node.index
    else
      preview.show_file(v, files, node.index)
    end
  end
  return node
end

-- Show file `index` from its start and put the sidebar cursor on it.
function M.show(v, files, index)
  preview.show_file(v, files, index)
  files.row = files.tree:file_row(index, true)
  if files.row then v.sidebar:set_cursor(files.row) end
end

-- Replace the sidebar with a commit's files, keeping the list position for Backspace.
function M.open(v, diff)
  if not v.opened then v.list_top = (v.sidebar:scroll() or {}).top or 1 end
  local files = { diff = diff, tree = diff:tree() }
  v.opened = files
  v.sidebar:document(files.tree:document())
  if diff:file_count() > 0 then
    M.show(v, files, 1)
  else
    v.sidebar:set_cursor(1)
    preview.notice(v, "no changes", files)
  end
  v.viewer:focus_pane(v, "files")
  v.viewer:render_header()
end

-- Preview the loaded commit, or open its files if Enter arrived during the load.
function M.show_commit(v, diff, loading)
  if loading.open and v.viewer:current() == v then
    M.open(v, diff)
  elseif diff:file_count() > 0 then
    preview.show_diff(v, diff, loading.key)
  else
    preview.notice(v, "no changes", loading.key)
  end
end

-- Enter can arrive before the selected commit's patch is ready.
function M.activate(v, key)
  local loading = preview.loading(v)
  local kept = preview.kept(v, key)
  if kept then
    M.open(v, kept)
  elseif loading and loading.key == key then
    loading.open = true
  end
end

-- The sidebar follows the file the preview reads. Folded folders stay folded
-- and take the cursor. Returns whether the sidebar cursor moved.
function M.follow(v, files)
  local index = preview.file(v, files)
  if not index or index == files.file then return false end
  files.file = index
  local row = files.tree:visible_file_row(index)
  if not row or row == v.sidebar:cursor() then return false end
  files.row = row
  v.sidebar:set_cursor(row)
  return true
end

-- What sidebar `row` identifies, for copying: a file path, or a commit ID
-- and subject.
function M.identity(files, row)
  local node = files.tree:node(row)
  if node and node.index then return files.diff:file(node.index).path end
  if node and node.commit then return node.commit.id .. " " .. node.commit.subject end
end

-- Toggle the folder at sidebar `row`, keeping the cursor on it.
function M.toggle(v, files, row)
  local toggled = files.tree:toggle(row)
  if toggled then
    files.row = toggled
    v.sidebar:set_cursor(toggled)
  end
end

-- Step `delta` files from the selection: the sidebar's row when it has
-- focus, else the file the preview reads.
function M.step(v, files, delta)
  local count = files.diff:file_count()
  if count == 0 then return end
  local node = v.focus == "files" and files.tree:node(v.sidebar:cursor() or 1)
  local index
  local commits = node and (node.section == "unpushed" or node.section == "unpulled")
  if node and not node.index and not commits then
    -- From a heading or folder, step to its first file or the one before.
    index = delta > 0 and node.first or node.first - 1
  else
    local file = node and node.index or (v.focus == "preview" and preview.file(v, files))
    index = (file or files.file or 0) + delta
  end
  M.show(v, files, math.max(1, math.min(count, index)))
end

-- The files under the sidebar's cursor or selection, as an inclusive range
-- of one section. Returns nil, and why when the rows span sections.
function M.range(v, files)
  local selection = v.sidebar:selection()
  local from = selection and selection.first or (v.sidebar:cursor() or 1)
  local to = selection and selection.last or from
  local first, last
  for row = from, to do
    local node = files.tree:node(row)
    if node and not node.commit then
      local lo, hi = node.index or node.first, node.index or node.last
      if lo <= hi then first, last = math.min(first or lo, lo), math.max(last or hi, hi) end
    end
  end
  if not first then return end
  local section = files.diff:file(first).section
  if files.diff:file(last).section ~= section then return nil, nil, nil, "select files of one section" end
  return first, last, section
end

return M
