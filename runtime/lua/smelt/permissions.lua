-- Permission policy for agent tool calls.
--
-- Every call has an access level:
--   "read"  reads files only.
--   "write" writes files inside the workspace, or runs a command in the
--           write sandbox (see `smelt.sandbox`).
--   "full"  writes outside the workspace, or runs without a sandbox.
--
-- Each mode allows calls up to its own `access` level. Anything above it
-- asks, or is denied when the mode sets `above = "deny"`. Path rules (see
-- `smelt.permissions.paths`) say where calls may go. Approving a tool or a
-- directory for the session lets calls run up to the approved level
-- without asking.
--
-- Customize the policy in init.lua:
--
--   smelt.extend("permissions.check", "my.policy", function(next, call)
--     if call.tool == "web_fetch" and call.args.url:find("example.com", 1, true) then
--       return "deny"
--     end
--     return next(call)
--   end)

local LEVEL = { read = 1, write = 2, full = 3 }

--- Whether a call reads or writes a path.
---@alias smelt.permissions.Intent "read"|"write"

---@class smelt.permissions.Path
---@field path string An absolute path the call reads or writes.
---@field intent smelt.permissions.Intent Whether it reads or writes the path.
---@field access smelt.permissions.Access What the call needs for this path.

--- Who runs the tool: smelt itself, an MCP server, or an agent natively:
--- Claude Code, or an agent that speaks the Agent Client Protocol.
---@alias smelt.permissions.Origin "smelt"|"mcp"|"claude-code"|"acp"

---@class smelt.permissions.Call
---@field tool string Tool name. An agent's call that shares a smelt tool's capability uses that tool's name and arguments.
---@field origin smelt.permissions.Origin Who runs the tool.
---@field native_tool? string The agent's own name for the tool, such as `"Bash"`; set only when an agent runs it.
---@field args table Tool arguments.
---@field access smelt.permissions.Access What the call may change.
---@field mode smelt.mode.Mode The active mode.
---@field paths smelt.permissions.Path[] The paths the tool declares, each with the access it needs.

local function paths_approved(call)
  if not call.paths or #call.paths == 0 then return false end
  for _, target in ipairs(call.paths) do
    if LEVEL[target.access] > LEVEL[call.mode.access]
      and not smelt.permissions.allowed({ path = target.path }, target.access) then
      return false
    end
  end
  return true
end

--- Decide one tool call: "allow" runs it, "ask" prompts the user and "deny"
--- blocks it. Change the policy with `smelt.extend("permissions.check", ...)`,
--- and call `next` to keep the default for everything else. Calls that touch
--- a `deny` path never reach it.
---@type fun(call: smelt.permissions.Call): "allow"|"ask"|"deny"
smelt.permissions.check = __smelt_internal.extension_point("permissions.check", function(call)
  if LEVEL[call.access] <= LEVEL[call.mode.access] then return "allow" end
  if smelt.permissions.allowed({ tool = call.tool }, call.access) then return "allow" end
  if paths_approved(call) then return "allow" end
  return call.mode.above
end)
__smelt_internal.remote.home("permissions.check", "caller")

-- Default path rules. Build caches are "allow", so sandboxed builds and
-- installs work without asking; credentials are "ask". Each entry follows
-- the tool's own environment override.
local getenv = smelt.os.getenv

local function env_or(name, default)
  local value = getenv(name)
  if value and value ~= "" then return value end
  return default
end

local cargo = env_or("CARGO_HOME", "~/.cargo")
local go_path = env_or("GOPATH", "~/go")
local data = env_or("XDG_DATA_HOME", "~/.local/share")
local config = env_or("XDG_CONFIG_HOME", "~/.config")

smelt.permissions.paths({
  [env_or("XDG_CACHE_HOME", "~/.cache")] = "allow", -- pip, uv, go build, deno, yarn v1, ...
  ["~/Library/Caches"] = "allow", -- the same tools on macOS
  [cargo .. "/registry"] = "allow",
  [cargo .. "/git"] = "allow",
  [env_or("RUSTUP_HOME", "~/.rustup")] = "allow", -- toolchains named by rust-toolchain.toml
  [env_or("GOMODCACHE", go_path .. "/pkg/mod")] = "allow",
  [env_or("npm_config_cache", "~/.npm")] = "allow",
  [env_or("BUN_INSTALL_CACHE_DIR", "~/.bun/install/cache")] = "allow",
  [data .. "/pnpm"] = "allow",
  ["~/Library/pnpm"] = "allow",
  ["~/.yarn/berry"] = "allow",
  [env_or("GRADLE_USER_HOME", "~/.gradle")] = "allow",
  ["~/.m2"] = "allow",

  ["~/.ssh"] = "ask",
  ["~/.ssh/known_hosts"] = "read",
  ["~/.ssh/config"] = "read",
  ["~/.gnupg"] = "ask",
  ["~/.password-store"] = "ask",
  ["~/.aws"] = "ask",
  ["~/.azure"] = "ask",
  [config .. "/gcloud"] = "ask",
  [config .. "/gh"] = "ask",
  ["~/.kube"] = "ask",
  ["~/.git-credentials"] = "ask",
  ["~/.netrc"] = "ask",
  [cargo .. "/credentials"] = "ask",
  [cargo .. "/credentials.toml"] = "ask",
  ["~/.pypirc"] = "ask",
  ["~/Library/Keychains"] = "ask",
  [env_or("CLAUDE_CONFIG_DIR", "~/.claude") .. "/.credentials.json"] = "ask",
  [env_or("CODEX_HOME", "~/.codex") .. "/auth.json"] = "ask",
  ["**/.env"] = "ask",
  ["**/.env.*"] = "ask",
  ["**/.env.example"] = "allow",
  ["**/.env.sample"] = "allow",
  ["**/.env.template"] = "allow",
})
