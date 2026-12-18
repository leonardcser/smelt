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
local function bind(key, action)
  bindings[#bindings + 1] = smelt.keymap.set("", prefix .. key, action)
end

for key, direction in pairs({
  w = "next", ["<C-w>"] = "next", W = "prev", p = "prev",
  h = "left", j = "down", k = "up", l = "right",
}) do
  bind(key, function() navigate(direction) end)
end

local function resize(key, axis, delta)
  bind(key, function()
    local win = smelt.win.current()
    if win then win:resize(axis, delta) end
  end)
end
resize("<lt>", "width", -4)
resize(">", "width", 4)
resize("-", "height", -1)
resize("+", "height", 1)
bind("=", function()
  local win = smelt.win.current()
  if win then win:equalize() end
end)

--- Remove the default Ctrl-W navigation and resizing bindings with `smelt.win.navigation:remove()`.
---@tier ui_host
---@type smelt.Reg
smelt.win.navigation = smelt.reg.compose(table.unpack(bindings))
