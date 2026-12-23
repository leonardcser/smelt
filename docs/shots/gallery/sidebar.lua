-- The files that changed, next to the chat. It keeps up with the agent. /sidebar goes there and back;
-- Enter opens a file in /diff or folds a folder.
local files, tree, win

local function refresh()
  smelt.spawn(function()
    local snapshot = smelt.git.diff()
    if not snapshot then return end
    files = snapshot.diff
    -- Folded folders stay folded.
    tree = files:tree(tree and tree:collapsed())
    if win then win:document(tree:document()) end
  end)
end
smelt.events.on({ "ready", "tool_end", "cwd_changed" }, refresh)

local function open()
  local row = win:cursor() or 1
  local node = tree and tree:node(row)
  if node and node.index then
    require("smelt.plugins.diff").open({ paths = { files:file(node.index).path } })
  elseif node then
    tree:toggle(row)
  end
end

smelt.ui.source("screen.right", "changes", function()
  win = smelt.win.new(smelt.buf.new({ readonly = true }), {
    name = "changes", surface = "readonly_text", hide_cursor = true, cursor_line = true, pad_left = 1,
  })
  if tree then win:document(tree:document()) end
  win:key("enter", open)
  win:key("esc", function() smelt.prompt.win:focus() end)
  return smelt.ui.leaf(win)
end, { height = "fill" })

smelt.cmd.register("sidebar", function()
  if smelt.win.current() == win then smelt.prompt.win:focus() else win:focus() end
end, { description = "go to the changed files", busy = "run" })
