-- Built-in /simplify command.

smelt.cmd.register("simplify", function(ctx)
  local arg = ctx.args[1]
  local body, err = smelt.skills.body("simplify")
  if not body then
    smelt.notify.error(err or "simplify skill not found")
    return
  end

  local display = "simplify"
  if arg and arg ~= "" then
    body = body .. "\n\n## Additional Focus\n\n" .. arg
    display = display .. " " .. arg
  end
  smelt.engine.submit_command({ name = "simplify", body = body, display = display })
end, {
  description = "review changed code for reuse, quality, and efficiency",
  args = { "<focus>" },
  busy = "queue_request",
})
