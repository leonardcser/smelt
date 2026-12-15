-- Let the agent list, attach and detach projects in the current session.

local changes = { add = "attach", remove = "detach" }

smelt.tools.register({
  name = "workspace",
  description = "List projects, add a project root or remove an inactive project from this session. Does not switch cwd, load project Lua or change explicit directory grants.",
  execution_mode = "sequential",
  headless = false,
  parameters = {
    type = "object",
    properties = {
      action = { type = "string", enum = { "list", "add", "remove" } },
      path = { type = "string", description = "Project root for add or remove. Absolute, relative or ~ path." },
    },
    required = { "action" },
  },
  prepare = function(args) return { workspace_change = changes[args.action] } end,
  preflight = function(args, prepared)
    if args.action == "list" then return end
    if not prepared.workspace_change then return "action must be list, add or remove" end
    if type(args.path) ~= "string" or not args.path:find("%S") then
      return "path is required for " .. args.action
    end
  end,
  access = function(args) return args.action == "list" and "read" or "write" end,
  paths = function(args) return args.action == "list" and {} or { args.path } end,
  summary = function(args, ctx)
    if not args.path then return args.action or "" end
    return smelt.tools.path_summary(args.path, ctx, { prefix = (args.action or "") .. " " })
  end,
  preview = function(args)
    if args.action == "add" then
      return smelt.layout.text("Include this checkout in search and /diff. Workspace permissions also cover its linked worktrees.")
    elseif args.action == "remove" then
      return smelt.layout.text("Detach this project from the session. Files and explicit directory grants are kept.")
    end
  end,
  execute = function(args)
    if args.action ~= "list" then
      local change = changes[args.action]
      if not change then return { is_error = true, content = "invalid workspace action" } end
      local ok, err = smelt.workspace[change](args.path)
      if not ok then return { is_error = true, content = err } end
    end
    local projects = smelt.workspace.projects()
    local lines = {}
    for i, project in ipairs(projects) do
      lines[i] = (project.active and "active: " or "attached: ") .. project.root
    end
    return { content = table.concat(lines, "\n"), metadata = { projects = projects } }
  end,
})
