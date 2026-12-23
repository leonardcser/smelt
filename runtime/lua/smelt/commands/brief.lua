-- Built-in /brief command.

local function parse_arg(arg)
  arg = arg or ""
  local scope, focus = arg:match("^(%S+)%s*(.*)$")
  if scope == "user" or scope == "internal" or scope == "all" then
    return scope, focus or ""
  end
  return "user", arg
end

smelt.cmd.register("brief", function(ctx)
  local arg = ctx.args[1]
  local body, err = smelt.skills.body("brief")
  if not body then
    smelt.notify.error(err or "brief skill not found")
    return
  end

  local scope, focus = parse_arg(arg)
  body = body .. "\n\n## Requested scope\n\n" .. scope
  if focus ~= "" then
    body = body .. "\n\n## Focus\n\n" .. focus
  end

  local display = "brief"
  if arg and arg ~= "" then display = display .. " " .. arg end
  smelt.engine.submit_command({ name = "brief", body = body, display = display })
end, {
  description = "summarize planned or completed changes compactly",
  args = { "[user|internal|all]", "<focus>" },
  busy = "queue_request",
})
