-- Built-in `bash` tool: the Rust built-in with the mode's sandbox and its
-- transcript presentation.

local M = {}
local transcript_defaults = require("smelt.transcript.defaults")

local DEFAULT_TIMEOUT_MS = 120000
local MAX_TIMEOUT_MS = 600000

-- Models sometimes send numbers and booleans as strings ("30000", "true").
local function num_arg(v, default)
  local n = tonumber(v)
  if n == nil or n ~= n then return default end
  return math.floor(n)
end

local function timeout_arg(v)
  return math.min(math.max(num_arg(v, DEFAULT_TIMEOUT_MS), 1), MAX_TIMEOUT_MS)
end

local LEVEL = { read = 1, write = 2, full = 3 }

-- The sandbox a command runs in: the mode's own level, so the command runs
-- without asking, or more when the model asks for it. With no sandbox on
-- this machine, every command runs unconfined and counts as "full".
function M.access(args, mode)
  local access = mode.access
  if LEVEL[args.access] and LEVEL[args.access] > LEVEL[access] then access = args.access end
  if access ~= "full" and not smelt.sandbox.status().available then return "full" end
  return access
end

-- Only the permission dialog needs the timeout. Keep the background badge.
local function title(block)
  local mode = type(block.args) == "table" and block.args.run_mode
  if mode == "background" or mode == "background_no_followup" then return end
  if type(block.summary) ~= "table" then return end
  local lines = { {} }
  for _, span in ipairs(block.summary[1] or {}) do
    if not span.title_suffix then table.insert(lines[1], span) end
  end
  for i = 2, #block.summary do lines[i] = block.summary[i] end
  return lines
end

smelt.transcript.register_tool("bash", {
  title = title,
  fold_summary = true,
  preview_syntax = "bash",
  description = function(block)
    local text = type(block.args) == "table" and block.args.description
    if type(text) ~= "string" then return end
    text = text:gsub("%s+", " "):gsub("^ ", ""):gsub(" $", "")
    if text ~= "" then return "# " .. text end
  end,
  body = function(block, ctx)
    if block.status == "denied" then return nil end
    local fields = block.output and block.output.content_fields
    local output = (fields and fields.captured) or block.output
    if output and (tonumber(output.content_bytes) or 0) > 0 then
      return transcript_defaults.render_tool_output(output, ctx)
    end
  end,
})

local def = __smelt_internal.tools.native("bash")
def.access = M.access
-- `summary` doubles as both the transcript header and the confirm dialog body.
-- Returning styled-lines (same shape as `buf:set_lines(lines)`) lets us
-- syntax-highlight the command without the renderer hard-coding bash.
def.summary = function(args)
  local cmd = args.command or ""
  if cmd == "" then return nil end
  local mode = args.run_mode
  local background = mode == "background" or mode == "background_no_followup"
  local timeout_ms = timeout_arg(args.timeout_ms)
  local lines = {}
  for line in (cmd .. "\n"):gmatch("([^\n]*)\n") do
    local spans = { { text = line, syntax = "bash" } }
    if #lines == 0 then
      -- The permission dialog says the command will run in the background.
      spans[#spans + 1] = background
          and { text = "background", style = { fg = "SmeltProcess" }, selectable = false, title_suffix = true }
        or {
          text = "(timeout: " .. smelt.text.format_duration(timeout_ms) .. ")",
          selectable = false,
          title_suffix = true,
          style = { dim = true },
        }
    end
    lines[#lines + 1] = spans
  end
  return lines
end
def.watchdog = { timeout_ms = DEFAULT_TIMEOUT_MS, max_ms = MAX_TIMEOUT_MS, grace_ms = 5000 }
smelt.tools.register(def)

local AGENTS = {
  type = "boolean",
  description = "Let the command run `smelt session start --wait [--mode MODE] TASK`, which gives a task to a new agent and prints its answer. "
    .. "Use it in a script to work through many similar tasks: run them in parallel, such as with xargs -P, and print only what you need. "
    .. "Without --wait it prints the agent's ID for `smelt session send --wait ID TEXT`. "
    .. "Agents beyond the limit wait their turn. Ending the command stops its agents.",
}

--- What `let_start_sessions` allows one command.
---@class smelt.tools.bash.SessionLimits
---@field limit integer How many sessions it may start.
---@field at_once integer How many of them may work at once. More wait for their turn.
---@field hosts? string[] The other machines it may start them on. Defaults to none.
---@field start? smelt.sessions.StartOpts What they start with. The command can choose other models, modes and directories, within the access of this session.

--- Give the tool an `agents` parameter. A command that the model sets it for
--- can start sessions with `smelt session start` and use those, also from the
--- sandbox. They end with the command. `limits` is called for each one.
---@param limits fun(): smelt.tools.bash.SessionLimits
---@return smelt.Reg
function M.let_start_sessions(limits)
  local bash = assert(smelt.tools.get("bash"))
  local run, properties = bash.execute, { agents = AGENTS }
  for name, property in pairs(bash.parameters.properties) do properties[name] = property end
  bash.parameters = { type = "object", required = bash.parameters.required, properties = properties }
  bash.execute = function(args, ctx)
    if tostring(args.agents) ~= "true" then return run(args, ctx) end
    return run(args, setmetatable({ sessions = limits() }, { __index = ctx }))
  end
  return smelt.tools.register(bash)
end

return M
