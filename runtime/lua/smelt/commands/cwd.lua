-- /cwd [path] - show or switch smelt's working directory, like the
-- `switch_cwd` tool. The user names the path, so no permission dialog is shown.

local function command(ctx)
  local args = ctx.args
  if #args == 0 then
    smelt.notify.info("cwd: " .. smelt.os.cwd())
    return
  end
  if #args > 1 then
    smelt.notify.error("usage: /cwd [path]")
    return
  end
  local out, err = smelt.session.switch_cwd(args[1])
  if not out then
    smelt.notify.error(err)
    return
  end
  smelt.notify.info("switching to " .. out.cwd)
end

smelt.cmd.register("cwd", command, {
  description = "show or switch the working directory",
  spec = { args = "PATH" }, complete = { "dir" },
  busy = "reject",
})
