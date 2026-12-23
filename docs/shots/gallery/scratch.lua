-- Notes that outlive the session. `/scratch` or <leader>bs opens them full screen in smelt's editor,
-- saved to scratch.md in your state directory as you type. `/scratch ideas` opens a note of its own.
local editor = require("smelt.editor")

local function open(ctx)
  local name = ctx.args[1] or "scratch"
  if not name:match("^[%w_-][%w_.-]*$") then return smelt.notify.error("invalid note name") end
  local dir = smelt.path.state_dir()
  if name ~= "scratch" then dir = smelt.path.join(dir, "scratch") end
  local ok, err = smelt.fs.mkdir(dir)
  if not ok then return smelt.notify.error("scratch: " .. err) end
  editor.open(smelt.path.join(dir, name .. ".md"), { label = name, mode = "edit", autosave = true })
end

smelt.cmd.register("scratch", open, { description = "open your notes", busy = "run" })
smelt.keymap.set("n", "<leader>bs", function() smelt.cmd.run("scratch") end, { description = "open your notes" })
