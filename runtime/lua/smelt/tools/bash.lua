-- Built-in `bash` tool: the Rust built-in with the mode's sandbox and its
-- transcript presentation.

local M = {}
local transcript_defaults = require("smelt.transcript.defaults")
local detach = require("smelt._detach")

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

local function format_duration(secs)
  if secs < 60 then
    return string.format("%ds", secs)
  elseif secs < 3600 then
    return string.format("%dm %ds", secs // 60, secs % 60)
  else
    local h = secs // 3600
    local rest = secs % 3600
    return string.format("%dh %dm %ds", h, rest // 60, rest % 60)
  end
end

local function format_timeout(ms)
  return format_duration(math.floor(ms / 1000))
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
  compact = function(block)
    return detach.waiting_hint(block)
  end,
  body = function(block, ctx)
    if block.status == "denied" then return nil end
    local items = {}
    local fields = block.output and block.output.content_fields
    local output = (fields and fields.captured) or block.output
    if output and (tonumber(output.content_bytes) or 0) > 0 then
      items[#items + 1] = transcript_defaults.render_tool_output(output, ctx)
    end
    local hint = detach.waiting_hint(block)
    if hint then items[#items + 1] = smelt.layout.gutter(hint, { text = "  " }) end
    if #items == 0 then return nil end
    return smelt.layout.vbox(items)
  end,
})

local def = smelt.tools.builtin("bash")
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
          text = "(timeout: " .. format_timeout(timeout_ms) .. ")",
          selectable = false,
          title_suffix = true,
          style = { dim = true },
        }
    end
    lines[#lines + 1] = spans
  end
  return lines
end
smelt.tools.register(__smelt_internal.tools.with_watchdog(def, { default_ms = DEFAULT_TIMEOUT_MS, max_ms = MAX_TIMEOUT_MS, grace_ms = 5000 }))

return M
