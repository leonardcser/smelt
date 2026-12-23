-- Built-in /reflect command.

smelt.cmd.register("reflect", function(ctx)
  local arg = ctx.args[1]
  local body, err = smelt.skills.body("reflect")
  if not body then
    smelt.notify.error(err or "reflect skill not found")
    return
  end

  local display = "reflect"
  if arg and arg ~= "" then
    body = body .. "\n\n## Additional Focus\n\n" .. arg
    display = display .. " " .. arg
  end
  smelt.engine.submit_command({ name = "reflect", body = body, display = display })
end, {
  description = "step back and rethink recent changes before moving on",
  args = { "<focus>" },
  busy = "queue_request",
})
