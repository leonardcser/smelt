-- A white page in a gray window, with a title bar, a menu and a close button that work, and a taskbar.
local SILVER, NAVY, WHITE, BLACK = { 192, 192, 192 }, { 0, 0, 128 }, { 255, 255, 255 }, { 0, 0, 0 }
local spec = smelt.theme.spec("github")
spec.groups.Normal = { fg = BLACK, bg = WHITE }
spec.groups.SmeltAccent = { fg = NAVY }
spec.groups.SmeltSeparator = { fg = { 128, 128, 128 } }
spec.groups.SmeltStatusBg = { bg = SILVER }
spec.groups.SmeltUserBg = { bg = { 223, 223, 223 } }
spec.groups.SmeltCodeBlockBg = { bg = { 239, 239, 239 } }
smelt.theme.apply(spec)

local ui = smelt.ui
local BAR, KEY, MENU = { fg = WHITE, bg = NAVY, bold = true }, { fg = BLACK, bg = SILVER, bold = true }, { fg = BLACK, bg = SILVER }
local function part(width, text, style, press)
  local buf = smelt.buf.new()
  buf:set_lines({ text })
  local win = smelt.win.new(buf, { surface = "inert", scrollbar = false, wrap = false, style = style })
  if press then
    win:on("press", function(event) if event.button == "left" then press() end end)
  end
  return { ui.leaf(win), width = width }
end
local function item(name, command)
  return part("fit", " " .. name .. " ", MENU, function() smelt.cmd.run(command) end)
end
smelt.headerline:set_view(function()
  local title = " ▣ " .. smelt.path.basename(smelt.os.cwd()) .. " - smelt"
  local gap = function() return part("fit", " ", BAR) end
  return ui.vbox({
    { ui.hbox({ part("fill", title, BAR), part("fit", " _ ", KEY), gap(), part("fit", " □ ", KEY), gap(), part("fit", " × ", KEY, smelt.quit), gap() }), height = 1 },
    { ui.hbox({ item("File", "files"), item("Session", "resume"), item("View", "theme"), item("Help", "help"), part("fill", "", MENU) }), height = 1 },
  })
end)

smelt.statusline:clear()
smelt.statusline:add("taskbar", function()
  local raised = { fg = BLACK, bg = { 223, 223, 223 } }
  return {
    { text = " ⊞ Start ", style = { fg = BLACK, bg = raised.bg, bold = true } },
    { text = " ▣ smelt ", style = { fg = BLACK, bg = WHITE } },
    { text = (" %s  %s "):format(smelt.signal.get("mode") or "read", smelt.time.format("%H:%M")), style = raised, align_right = true },
  }
end)
smelt.timer.every(1000, function() smelt.statusline:invalidate() end)
