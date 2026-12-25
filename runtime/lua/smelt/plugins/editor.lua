-- /open and /edit, `smelt open` and `smelt edit`: show and change files without
-- leaving smelt.
local editor = require("smelt.editor")

local function register(name, mode, desc)
  local spec = require("smelt.subcommands." .. name)
  smelt.cmd.register(name, function(ctx)
    if ctx.args[1] then editor.location(ctx.args[1], mode) else editor.recent(mode) end
  end, { description = desc, spec = spec, complete = { editor.complete_location }, busy = "run" })
  smelt.cli.on_command(name, function(args)
    if not args[1] then return smelt.quit({ code = 1, message = "expected a file path" }) end
    editor.location(args[1], mode, true)
  end)
end
register("open", "view", "view file[:line[:column]], or pick a recent one")
register("edit", "edit", "edit file[:line[:column]], or pick a recent one")
