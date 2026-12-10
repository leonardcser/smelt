-- Built-in grep tool: the Rust built-in with its transcript presentation.

local transcript_defaults = require("smelt.transcript.defaults")

local function requested_mode(args)
  local mode = args.output_mode
  if mode == nil or mode == "" then return "files_with_matches" end
  return mode
end

local function count_unit_for_mode(mode)
  if mode == "files_with_matches" then return "file" end
  if mode == "content" then return "line" end
  return "match"
end

local function grep_collapsed_detail(block)
  local output = block.output

  local mode = requested_mode((block and block.args) or {})
  local metadata = output and output.metadata
  if type(metadata) == "table" and type(metadata.display_count) == "table" then
    return transcript_defaults.display_count_text(block, { unit = count_unit_for_mode(mode) })
  end

  return tostring((output and output.content_lines) or 0) .. " matches"
end

smelt.transcript.register_tool("grep", {
  body = function(block, ctx)
    if not block.output then return nil end
    return transcript_defaults.render_tool_output_tail(block.output, ctx)
  end,
  compact = grep_collapsed_detail,
})

local def = smelt.tools.builtin("grep")
def.summary = function(args, ctx)
  local pattern = args.pattern or ""
  local path = args.path or ""
  if path == "" then return pattern end
  local summary = smelt.tools.path_summary(path, ctx, { prefix = pattern .. " in " })
  if summary == "" then return pattern end
  return summary
end
smelt.tools.register(__smelt_internal.tools.with_watchdog(def, { default_ms = 30000, max_ms = 120000, grace_ms = 5000 }))
