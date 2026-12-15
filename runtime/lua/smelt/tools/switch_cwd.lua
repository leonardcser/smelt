local function trim(s)
  return (s or ""):gsub("^%s+", ""):gsub("%s+$", "")
end

smelt.transcript.register_tool("switch_cwd", {
  body = function() return nil end,
})

smelt.tools.register({
  name = "switch_cwd",
  description = "Change smelt's directory, prompt context and workspace permissions for future calls. Unlike shell cd, this persists.",
  -- The cwd decides the workspace, so moving outside it counts as "full".
  access = "write",
  execution_mode = "sequential",
  headless = false,
  parameters = {
    type = "object",
    properties = {
      path = {
        type = "string",
        description = "Absolute, relative or ~ path.",
      },
    },
    required = { "path" },
  },
  summary = function(args, ctx)
    return smelt.tools.path_summary(trim(args.path or ""), ctx)
  end,
  paths = function(args)
    return { trim(args.path or "") }
  end,
  execute = function(args)
    local path = trim(args.path or "")
    if path == "" then
      return { content = "path is required", is_error = true }
    end
    local out, err = smelt.session.switch_cwd(path)
    if not out then
      return { content = err, is_error = true }
    end
    return {
      content = "cwd: " .. out.cwd,
      metadata = out,
    }
  end,
})
