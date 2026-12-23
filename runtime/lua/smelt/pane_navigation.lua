-- A floating window navigates its own leaves first. At its edge, or from
-- a side split, return to the primary pane underneath it.
local function navigate(direction)
  if smelt.prompt.win:focused() then
    if not smelt.transcript.is_empty() then smelt.transcript.focus() end
  elseif smelt.transcript.win:focused() then
    smelt.prompt.win:focus()
  elseif not smelt.win.move_focus(direction) then
    if smelt.focus() == "transcript" then smelt.transcript.focus()
    else smelt.prompt.win:focus() end
  end
end

local prefix = "<C-w>"
local bindings = { smelt.keymap.timeout(prefix, 750) }
local function bind(key, desc, action)
  bindings[#bindings + 1] = smelt.keymap.set("", prefix .. key, action, { description = desc })
end

for key, pane in pairs({
  w = { "next", "Next pane" }, ["<C-w>"] = { "next", "Next pane" },
  W = { "prev", "Previous pane" }, p = { "prev", "Previous pane" },
  h = { "left", "Pane to the left" }, j = { "down", "Pane below" },
  k = { "up", "Pane above" }, l = { "right", "Pane to the right" },
}) do
  bind(key, pane[2], function() navigate(pane[1]) end)
end

local function resize(key, desc, axis, delta)
  bind(key, desc, function()
    local win = smelt.win.current()
    if win then win:resize(axis, delta) end
  end)
end
resize("<lt>", "Narrower pane", "width", -4)
resize(">", "Wider pane", "width", 4)
resize("-", "Shorter pane", "height", -1)
resize("+", "Taller pane", "height", 1)
bind("=", "Equalize panes", function()
  local win = smelt.win.current()
  if win then win:equalize() end
end)

--- Remove the default Ctrl-W navigation and resizing bindings with `smelt.win.navigation:remove()`.
---@tier ui_host
---@type smelt.Reg
smelt.win.navigation = smelt.reg.compose(table.unpack(bindings))
