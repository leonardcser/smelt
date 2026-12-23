-- Built-in write_file tool: the Rust built-in with its file preview and transcript presentation.

local transcript_defaults = require("smelt.transcript.defaults")

local function argument_field(block, name)
  for _, field in ipairs(block.argument_fields or {}) do
    if field.name == name then return field end
  end
  return nil
end

local function retained_file_view(block)
  local content = argument_field(block, "content")
  if not content or not content.content_id then return smelt.layout.empty() end
  local path = (block.args and block.args.file_path) or ""
  return smelt.layout.content(content.content_id, {
    format = "file",
    path = path,
  })
end

local function argument_file_view(args)
  return smelt.layout.file_view({
    content = args.content or "",
    path = args.file_path or "",
  })
end

smelt.transcript.register_tool("write_file", {
  denied = "not written",
  body = function(block, ctx, opts)
    if block.output and block.output.is_error then
      return transcript_defaults.render_tool_output_tail(block.output, ctx, opts)
    end
    return retained_file_view(block)
  end,
  draft = function(block)
    return retained_file_view(block)
  end,
  compact = function(block, ctx)
    if block.output and block.output.is_error then
      return transcript_defaults.render_tool_output_tail(block.output, ctx, {
        rows = (ctx and ctx.limits and ctx.limits.collapsed_error_rows) or 4,
        keep = "head",
        marker = "below",
      })
    end
    local content = argument_field(block, "content")
    local lines = content and content.content_lines or 0
    local label = lines .. " line" .. (lines == 1 and "" or "s")
    if block.status == "ok" then return "wrote " .. label end
    return label
  end,
})

local def = __smelt_internal.tools.native("write_file")
def.summary = function(args, ctx)
  return smelt.tools.path_summary(args.file_path or "", ctx)
end
def.preview = argument_file_view
smelt.tools.register(def)
