-- A scratch buffer that outlives the session. `/scratch` or <leader>bs opens it in a window that
-- edits like the prompt, Vim and undo included, and it saves to scratch.md in your state directory
-- as you type. :w saves now; :q closes it, or Esc when Vim is off.
local dir = smelt.path.expand((smelt.os.getenv("XDG_STATE_HOME") or "~/.local/state") .. "/smelt")
local file = smelt.path.join(dir, "scratch.md")
local SAVE_DELAY_MS = 300

-- The open scratch: its buffer, window, :w command, latest text and the pending save.
local ui

local function save(text)
  local ok, err = smelt.fs.mkdir(dir)
  if ok then ok, err = smelt.fs.write(file, text .. "\n") end
  if not ok then smelt.notify.error("scratch: " .. tostring(err)) end
end

local function save_now()
  if ui.pending then
    ui.pending:remove()
    ui.pending = nil
  end
  save(ui.text)
end

-- Save a burst of typing once it settles.
local function save_soon()
  if ui.pending then ui.pending:remove() end
  ui.pending = smelt.timer.after(SAVE_DELAY_MS, function()
    ui.pending = nil
    save(ui.text)
  end)
end

local function open()
  local text = (smelt.fs.read(file) or ""):gsub("\n$", "")
  local buf = smelt.buf.new({ name = "scratch", undo = 1000 })
  buf:set_source(text)
  local vim = smelt.settings.vim
  local win = smelt.win.new(buf, {
    name = "scratch", surface = "editable_text", vim_enabled = vim, gutter = "line_numbers", pad_right = 1,
  })
  ui = { win = win, text = text, write = smelt.cmd.register("w", save_now, { hidden = true }) }
  win:on("text_changed", function(ev)
    ui.text = ev.text
    save_soon()
  end)
  win:on("close", function()
    save_now()
    ui.write:remove()
    ui = nil
  end)
  smelt.overlay.new({
    name = "scratch", title = " scratch ", border = { all = "Comment" },
    anchor = "center", width = "80%", height = "70%", layout = smelt.ui.leaf(win),
    -- With Vim, only :q closes it; without, Esc does.
    modal = not vim,
  })
  win:focus()
  if vim then smelt.vim.set_mode("normal") end
end

local function show()
  if ui then ui.win:focus() else open() end
end
smelt.keymap.set("n", "<leader>bs", show, { desc = "scratch buffer" })
smelt.cmd.register("scratch", show, { desc = "open the scratch buffer" })

-- Quitting smelt or /reload ends the plugin before a pending save runs.
smelt.events.on("unload", function()
  if ui and ui.pending then save(ui.text) end
end)
