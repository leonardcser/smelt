-- Built-in stop_process tool: the Rust built-in, summarized by job id.

local defaults = require("smelt.transcript.defaults")
smelt.transcript.register_tool("stop_process", {
  body = function(block, ctx)
    if not block.output then return nil end
    local fields = block.output.content_fields
    return defaults.render_tool_output_tail((fields and fields.captured) or block.output, ctx)
  end,
})

local def = __smelt_internal.tools.native("stop_process")
def.summary = function(args)
  return args.id or ""
end
smelt.tools.register(def)
