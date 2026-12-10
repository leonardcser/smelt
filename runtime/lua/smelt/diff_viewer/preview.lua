-- The patch pane of a /diff view: what it shows, and the comparison loading
-- for it. A view `v` has `v.preview`, `v.preview_buf` and `v.preview_task`, a
-- slot (see `util`) that loads comparisons. This module keeps `v.shown`, the
-- key of what the pane shows (a file set, a commit ID or the combined branch
-- changes), and `v.shown_diff`, the diff it shows. Showing anything cancels
-- the load in flight, so a late result never covers a newer selection.
--
-- `v.near` keeps the patches around the selection by key, and `v.near_task`
-- loads them ahead (see `preload`), so stepping to a neighbor shows it at
-- once. Their keys name comparisons that never change, such as commit IDs.

local util = require("smelt.diff_viewer.util")

local M = {}

-- A load says so only once it takes this long, so fast ones never flash.
local LOADING_DELAY_MS = 150

function M.cancel(v)
  local loading = M.loading(v)
  if loading then loading.timer:remove() end
  v.preview_task:cancel()
  v.near_task:cancel()
end

-- Draw a dim one-line message, and a key hint that is dropped rather than
-- cut off when the pane is narrow.
local function message(v, text, hint)
  local line = { { text = text, style = "Comment" } }
  local width = v.preview:content_width()
  if hint and (not width or smelt.text.width(text .. "  " .. hint) <= width) then
    line[2] = { text = "  " .. hint, style = { dim = true } }
  end
  v.preview_buf:set_lines({ line })
end

-- Show a message. `key` names what it stands for, such as a commit without
-- changes.
function M.notice(v, text, hint, key)
  M.cancel(v)
  v.preview:document(nil)
  v.shown, v.shown_diff = key, nil
  message(v, text, hint)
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
  M.notice(v, "Comparison failed: " .. util.summary(err), "r retry")
end

-- The kept patch of `key`, if any.
function M.kept(v, key)
  return v.near[key]
end

-- Load the comparison `opts` of `smelt.git.diff` for `key`, unless the pane
-- shows or loads it already. A kept patch shows at once; otherwise the pane
-- stays blank until the load is slow. `done(diff, err, loading)` shows the
-- result; `loading.open` is set when Enter asked to open it meanwhile.
function M.load(v, key, opts, done)
  if M.has(v, key) then return end
  M.notice(v, "")
  local kept = v.near[key]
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

-- Keep the patches of `targets`, a list of `{ key, opts, diff? }` with the
-- selection and its neighbors, and drop the others. The missing ones load in
-- the background; `loaded(target, diff)` runs for each. Showing anything
-- cancels the load.
function M.preload(v, targets, loaded)
  local near, missing = {}, {}
  for _, target in ipairs(targets) do
    near[target.key] = target.diff or v.near[target.key]
    if not near[target.key] then missing[#missing + 1] = target end
  end
  v.near = near
  if #missing == 0 then return end
  v.near_task:run(nil, function()
    local diffs = {}
    for i, target in ipairs(missing) do
      local result = smelt.git.diff(target.opts)
      diffs[i] = result and result.diff
    end
    return diffs
  end, function(diffs)
    for i, target in ipairs(missing) do
      if diffs[i] then
        near[target.key] = diffs[i]
        if loaded then loaded(target, diffs[i]) end
      end
    end
  end)
end

return M
