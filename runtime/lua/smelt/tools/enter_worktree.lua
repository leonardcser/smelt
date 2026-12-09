local function trim(s)
  return (s or ""):gsub("^%s+", ""):gsub("%s+$", "")
end

-- The folder name smelt derives from `name`, for the call summary.
local function display_name(name)
  local out = {}
  local last_dash = false
  for ch in trim(name):lower():gmatch(".") do
    local dash = ch:match("%s") or ch == "-" or ch == "_" or ch == "." or ch == "/"
    if ch:match("%w") then
      out[#out + 1] = ch
      last_dash = false
    elseif dash and not last_dash and #out > 0 then
      out[#out + 1] = "-"
      last_dash = true
    end
    if #out >= 64 then break end
  end
  local s = table.concat(out):gsub("%-+$", "")
  return s ~= "" and s or trim(name)
end

local function instructions(info)
  return table.concat({
    "entered managed worktree " .. (info.name or ""),
    "path: " .. (info.path or ""),
    "branch: " .. (info.branch or ""),
    "base: " .. (info.base or ""),
  }, "\n")
end

local function detail(info)
  return smelt.layout.runs({
    { { text = "branch", style = { dim = true } }, { text = "  " }, { text = info.branch or "" } },
    { { text = "base", style = { dim = true } }, { text = "    " }, { text = info.base or "" } },
    { { text = "path", style = { dim = true } }, { text = "    " }, { text = info.path or "" } },
  })
end

smelt.transcript.register_tool("enter_worktree", {
  body = function(block)
    local info = block.output and block.output.metadata
    if not info then return nil end
    return detail(info)
  end,
})

smelt.tools.register({
  name = "enter_worktree",
  description = "Create or open a managed git worktree and switch smelt's actual process working directory into it. Use this when the user asks to implement in a new worktree.",
  -- Path rules on the worktree directory decide the access: "write" inside
  -- the workspace, "full" for an external `worktree_root`. An unknown
  -- directory counts as "full".
  access = function()
    return smelt.worktree.dir() and "write" or "full"
  end,
  paths = function()
    return { smelt.worktree.dir() }
  end,
  execution_mode = "sequential",
  headless = false,
  claude_code = { replaces = { "EnterWorktree" } },
  parameters = {
    type = "object",
    properties = {
      name = {
        type = "string",
        description = "Semantic worktree name. Smelt lowercases it, replaces spaces with dashes, removes unsafe folder characters, and deduplicates conflicts.",
      },
      base = {
        type = "string",
        description = "Optional git base ref for new worktrees (default: main if present, else master, else HEAD).",
      },
    },
    required = { "name" },
  },
  summary = function(args)
    return display_name(args.name or "")
  end,
  execute = function(args)
    local info, err = smelt.worktree.enter({ name = args.name or "", base = args.base })
    if not info then
      return { content = err, is_error = true }
    end
    return {
      content = instructions(info),
      metadata = info,
    }
  end,
})
