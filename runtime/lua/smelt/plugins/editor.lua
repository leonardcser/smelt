-- /open and /edit show and change files without leaving smelt.
local editor = require("smelt.editor")
local file = require("smelt.subcommands.edit")

local function register(name, mode, desc)
  smelt.cmd.register(name, function(ctx)
    if ctx.args[1] then editor.location(ctx.args[1], mode) else editor.recent(mode) end
  end, { description = desc, spec = file, complete = { editor.complete_location }, busy = "run" })
end
register("open", "view", "view file[:line[:column]], or pick a recent one")
register("edit", "edit", "edit file[:line[:column]], or pick a recent one")

smelt.cli.on_command("edit", function(args)
  if not args[1] then return smelt.quit({ code = 1, message = "expected a file path" }) end
  editor.location(args[1], "edit", true)
end)
