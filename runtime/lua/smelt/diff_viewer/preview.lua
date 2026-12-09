-- The patch pane of a /diff view: what it shows, and the comparison loading
-- for it. A view `v` has `v.preview`, `v.preview_buf` and `v.preview_task`, a
-- slot (see `util`) that loads comparisons. This module keeps `v.shown`, the
-- key of what the pane shows (a file set, a commit ID or the combined branch
-- changes), and `v.shown_diff`, the diff it shows. Showing anything cancels
-- the load in flight, so a late result never covers a newer selection.

local util = require("smelt.diff_viewer.util")

local M = {}

function M.cancel(v)
  v.preview_task:cancel()
end

-- A dim one-line message, and a key hint that is dropped rather than cut
-- off when the pane is narrow. `key` names what the message stands for,
-- such as a commit without changes.
function M.notice(v, text, hint, key)
  M.cancel(v)
  v.preview:document(nil)
  v.shown, v.shown_diff = key, nil
  local line = { { text = text, style = "Comment" } }
  local width = v.preview:content_width()
  if hint and (not width or smelt.text.width(text .. "  " .. hint) <= width) then
    line[2] = { text = "  " .. hint, style = { dim = true } }
  end
  v.preview_buf:set_lines({ line })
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
-- at the top and the left edge in view.
function M.show_file(v, files, index)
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
  v.preview:pan(-((v.preview:scroll() or {}).left or 0))
end

-- The file of `files` the pane reads, or nil when it shows something else.
function M.file(v, files)
  if v.shown ~= files or v.shown_diff ~= files.diff then return end
  local scroll = v.preview:scroll()
  if scroll then return files.diff:file_at(math.max(scroll.top, v.preview:cursor() or 1)) end
end

-- What loads for the pane: `{ key, open }`, or nil.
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
  M.notice(v, "Comparison failed: " .. util.summary(err), "r retry")
end

-- Load the comparison `opts` of `smelt.git.diff` for `key`, unless the pane
-- shows or loads it already. `done(diff, err, loading)` shows the result;
-- `loading.open` is set when Enter asked to open it meanwhile.
function M.load(v, key, opts, done)
  if M.has(v, key) then return end
  M.notice(v, "Loading")
  local loading = { key = key }
  v.preview_task:run(loading, function() return smelt.git.diff(opts) end, function(result, err)
    done(result and result.diff, err, loading)
  end)
end

return M
