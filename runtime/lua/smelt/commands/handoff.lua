-- Built-in /handoff command.

smelt.cmd.register("handoff", function(ctx)
  local arg = ctx.args[1]
  local body, err = smelt.skills.body("handoff")
  if not body then
    smelt.notify.error(err or "handoff skill not found")
    return
  end

  local display = "handoff"
  if arg and arg ~= "" then
    body = body .. "\n\n## Additional Focus\n\n" .. arg
    display = display .. " " .. arg
  end
  smelt.engine.submit_command({ name = "handoff", body = body, display = display })
end, {
  description = "write a continuation handoff for another agent",
  args = { "<focus>" },
  busy = "queue_request",
})
