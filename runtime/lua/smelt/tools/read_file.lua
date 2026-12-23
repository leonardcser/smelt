-- Built-in read_file tool: the Rust built-in with its transcript presentation.

local transcript_defaults = require("smelt.transcript.defaults")
local read_summary = require("smelt.transcript.read_summary")

smelt.transcript.register_tool("read_file", {
  body = function(block, ctx)
    if not block.output then return nil end
    local fields = block.output.content_fields
    return transcript_defaults.render_tool_output_tail((fields and fields.numbered) or block.output, ctx)
  end,
  compact = function(block)
    local fields = block.output and block.output.content_fields
    if fields and fields.image then return "image" end
    local output = (fields and fields.numbered) or block.output
    return tostring((output and output.content_lines) or 0) .. " lines"
  end,
})

local def = __smelt_internal.tools.native("read_file")
def.summary = function(args, ctx)
  return read_summary(args or {}, nil, ctx)
end
def.watchdog = { timeout_ms = 15000, max_ms = 60000 }
smelt.tools.register(def)
