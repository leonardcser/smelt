-- Built-in read_file tool: the Rust built-in with its transcript presentation.

local transcript_defaults = require("smelt.transcript.defaults")

local DEFAULT_LINE_LIMIT = 2000

local function line_count(content)
  if type(content) == "number" then return content end
  if content == nil or content == "" then return 0 end
  return smelt.text.line_count(content)
end

local function range_display(args, content)
  args = args or {}
  local has_offset = args.offset ~= nil
  local has_limit = args.limit ~= nil
  local offset = math.max(1, math.floor(tonumber(args.offset) or 1))
  local limit = tonumber(args.limit)
  if limit and limit > 0 then
    limit = math.floor(limit)
  else
    limit = DEFAULT_LINE_LIMIT
  end

  local reached_limit = content ~= nil and line_count(content) >= limit
  if not has_offset and not has_limit and not reached_limit then return "" end
  if limit == DEFAULT_LINE_LIMIT and not reached_limit then
    return has_offset and (":" .. tostring(offset)) or ""
  end
  return ":" .. tostring(offset) .. "-" .. tostring(offset + limit - 1)
end

function smelt.tools.read_file_summary(args, content, ctx)
  args = args or {}
  return smelt.tools.path_summary(args.file_path or "", ctx, { suffix = range_display(args, content) })
end

smelt.transcript.register_tool("read_file", {
  body = function(block, ctx)
    if not block.output then return nil end
    local fields = block.output.content_fields
    return transcript_defaults.render_tool_output_tail((fields and fields.numbered) or block.output, ctx)
  end,
  compact = function(block)
    local fields = block.output and block.output.content_fields
    local output = (fields and fields.numbered) or block.output
    return tostring((output and output.content_lines) or 0) .. " lines"
  end,
})

local def = smelt.tools.builtin("read_file")
def.summary = function(args, ctx)
  return smelt.tools.read_file_summary(args or {}, nil, ctx)
end
smelt.tools.register(__smelt_internal.tools.with_watchdog(def, { default_ms = 15000, max_ms = 60000 }))
