-- The patch pane of a /diff view: what it shows, and the comparison loading
-- for it. A view `v` has `v.preview` and `v.preview_buf`; `attach` adds
-- `v.preview_task`, a slot that loads comparisons. This module keeps
-- `v.shown`, the key of what the pane shows (a file set, a commit ID or the
-- combined branch changes), and `v.shown_diff`, the diff it shows. Showing
-- anything cancels the load in flight, so a late result never covers a newer
-- selection.
--
-- `v.near` keeps the patches around the selection by key, loaded and
-- highlighted ahead, so stepping to a neighbor shows it at once. Its targets
-- are `{ key, opts, value? }`, where `opts` are the `smelt.git.diff` options;
-- their keys name comparisons that never change, such as commit IDs.

local nearby = require("smelt.nearby")
local slot = require("smelt.slot")
local rows = require("smelt.widgets.rows")
local util = require("smelt.diff_viewer.util")

local M = {}

-- A load says so only once it takes this long, so fast ones never flash.
local LOADING_DELAY_MS = 150

-- Give view `v` the loading state of its pane.
function M.attach(v)
  v.preview_task = slot.new()
  v.near = nearby.new({
    load = function(target)
      local result = smelt.git.diff(target.opts)
      return result and result.diff
    end,
    -- A patch shows from its top.
    warm = function(diff)
      local height = (v.preview:rect() or {}).height or smelt.terminal.size().height
      return diff:document():warm({ height = height })
    end,
  })
end

function M.cancel(v)
  local loading = M.loading(v)
  if loading then loading.timer:remove() end
  v.preview_task:cancel()
  v.near:cancel()
end

-- Draw a muted message.
local function message(v, text)
  v.preview_buf:set_lines(text == "" and { "" } or rows.empty(text))
end

-- Show a message. `key` names what it stands for, such as a commit without
-- changes.
function M.notice(v, text, key)
  M.cancel(v)
  v.preview:document(nil)
  v.shown, v.shown_diff = key, nil
  message(v, text)
end

-- Show `diff` from its top, unless the pane shows it for `key` already.
function M.show_diff(v, diff, key)
  M.cancel(v)
  if v.shown == key and v.shown_diff == diff then return end
  v.shown, v.shown_diff = key, diff
  v.preview:document(diff:document())
  v.preview:set_scroll(1)
  v.preview:set_cursor(1)
end

-- Show file `index` of the file set `files` from its start: its header row
-- at the top and the left edge in view. The pane stays blank while the
-- patches of `files` load.
function M.show_file(v, files, index)
  if files.listed then
    M.notice(v, "")
    files.file = index
    return
  end
  M.cancel(v)
  if v.shown ~= files or v.shown_diff ~= files.diff then
    v.shown, v.shown_diff = files, files.diff
    v.preview:document(files.diff:document())
  end
  files.file = index
  local row = files.diff:file_row(index)
  if row then
    v.preview:set_scroll(row)
    v.preview:set_cursor(row)
  end
  -- A hidden pane scrolls once it shows (see `reveal`).
  v.pending_top = not v.preview:rect() and row or nil
  v.preview:pan(-((v.preview:scroll() or {}).left or 0))
end

-- The pane shows again: put the file shown while it was hidden on top.
function M.reveal(v)
  local top = v.pending_top
  v.pending_top = nil
  if top then v.preview:set_scroll(top) end
end

-- The file of `files` the pane reads, or nil when it shows something else.
function M.file(v, files)
  if v.shown ~= files or v.shown_diff ~= files.diff then return end
  local scroll = v.preview:scroll()
  if scroll then return files.diff:file_at(math.max(scroll.top, v.preview:cursor() or 1)) end
end

-- What loads for the pane: `{ key, open, timer }`, or nil.
function M.loading(v)
  return v.preview_task:info()
end

-- Whether the pane shows `key` or loads it.
function M.has(v, key)
  local loading = M.loading(v)
  return v.shown == key or (loading ~= nil and loading.key == key)
end

-- Show why a comparison failed.
function M.failed(v, err)
  M.notice(v, "comparison failed: " .. util.summary(err))
end

-- The kept patch of `key`, if any.
function M.kept(v, key)
  return v.near:get(key)
end

-- Load the comparison `opts` of `smelt.git.diff` for `key`, unless the pane
-- shows or loads it already. A kept patch shows at once; otherwise the pane
-- stays blank until the load is slow. `done(diff, err, loading)` shows the
-- result; `loading.open` is set when Enter asked to open it meanwhile.
function M.load(v, key, opts, done)
  if M.has(v, key) then return end
  M.notice(v, "")
  local kept = v.near:get(key)
  if kept then
    done(kept, nil, { key = key })
    return
  end
  local loading = { key = key }
  loading.timer = smelt.timer.after(LOADING_DELAY_MS, function() message(v, "loading") end)
  v.preview_task:run(loading, function() return smelt.git.diff(opts) end, function(result, err)
    loading.timer:remove()
    done(result and result.diff, err, loading)
  end)
end

return M
