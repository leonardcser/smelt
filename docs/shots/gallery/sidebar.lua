-- Browse project files in a draggable sidebar. /sidebar focuses it, Enter previews, Esc returns to the prompt and q hides it.
local ui, fs, path = smelt.ui, smelt.fs, smelt.path
local panel, window, directory, focus_on_open

local function explorer()
  local heading = smelt.buf.new({ readonly = true })
  local list = smelt.list.new({
    empty_text = "(empty)",
    render = function(item)
      if item.dir then return { spans = { { text = item.name .. "/", style = "SmeltAccent" } } } end
      return { text = item.name }
    end,
  })
  local win = list:win()
  window = win

  local function browse(dir)
    local entries, err = fs.read_dir(dir)
    if not entries then return smelt.notify.warn(err) end
    local items = {}
    for _, entry in ipairs(entries) do
      local name = path.basename(entry.path)
      if name ~= ".git" and entry.kind ~= "other" then
        items[#items + 1] = { path = entry.path, name = name, dir = entry.kind == "dir" }
      end
    end
    table.sort(items, function(a, b)
      if a.dir ~= b.dir then return a.dir end
      return a.name < b.name
    end)
    directory = dir
    heading:set_lines({ { { text = path.basename(dir) or dir, style = "SmeltAccent" } } })
    list:set_items(items, { key = function(item) return item.path end })
  end

  win:on("submit", function()
    local item = list:selected()
    if not item then return end
    if item.dir then return browse(item.path) end
    local file, err = smelt.document.file(item.path)
    if not file then return smelt.notify.warn(err) end
    local preview = ui.text({ interactive = true, wrap = false })
    preview:document(file:document())
    smelt.dialog.new({ title = item.name, panels = { { preview } }, height = "70%", scope = "dialog.view" })
  end)
  win:key("backspace", function() browse(path.parent(directory) or directory) end)
  win:key("r", function() browse(directory) end)
  win:key("esc", function() smelt.prompt.win:focus() end)
  win:key("q", function()
    smelt.prompt.win:focus()
    panel:remove()
    panel, window = nil, nil
  end)
  smelt.signal.on("cwd", function() browse(smelt.os.cwd()) end)
  browse(directory or smelt.os.cwd())
  if focus_on_open then
    focus_on_open = false
    win:focus()
  end
  return ui.vbox({
    { ui.leaf(ui.text({ buf = heading, wrap = false })), height = 1 },
    { ui.leaf(win), height = "fill" },
    { ui.leaf(ui.text({ text = "⌫ up  r refresh  q quit" })), height = "fit" },
  })
end

local function show()
  panel = ui.source("screen.left", "files", explorer, { height = "fill" })
end
show()
smelt.cmd.register("sidebar", function()
  if window and window:buf() then return window:focus() end
  focus_on_open = true
  if not panel then show() end
end, { description = "Show and focus project files", busy = "run" })
