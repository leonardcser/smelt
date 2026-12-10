-- Built-in glob tool: the Rust built-in with its transcript presentation.

local transcript_defaults = require("smelt.transcript.defaults")

local function describe(args, ctx)
  local pattern = args.pattern or ""
  local path = args.path or ""
  if path == "" then
    return pattern
  end
  local summary = smelt.tools.path_summary(path, ctx, { prefix = pattern .. " in " })
  if summary == "" then return pattern end
  return summary
end

local function glob_collapsed_detail(block)
  local output = block.output

  local metadata = output and output.metadata
  if type(metadata) == "table" and type(metadata.display_count) == "table" then
    return transcript_defaults.display_count_text(block, { unit = "file" })
  end

  return tostring((output and output.content_lines) or 0) .. " files"
end

smelt.transcript.register_tool("glob", {
  body = function(block, ctx)
    if not block.output then return nil end
    return transcript_defaults.render_tool_output_tail(block.output, ctx)
  end,
  compact = glob_collapsed_detail,
})

local def = smelt.tools.builtin("glob")
def.summary = describe
smelt.tools.register(__smelt_internal.tools.with_watchdog(def, { default_ms = 30000, max_ms = 120000, grace_ms = 5000 }))
