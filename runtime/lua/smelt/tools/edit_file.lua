-- Built-in edit_file tool: the Rust built-in with its diff preview and transcript presentation.

local transcript_defaults = require("smelt.transcript.defaults")

local function edit_fields(args)
  return args.file_path or "", args.old_string or "", args.new_string or "", args.replace_all == true
end

local function argument_field(block, name)
  for _, field in ipairs(block.argument_fields or {}) do
    if field.name == name then return field end
  end
  return nil
end

local function retained_diff(old_content, new_content, path, anchor, full_file)
  if not (old_content and old_content.content_id and new_content and new_content.content_id) then
    return nil
  end
  return smelt.layout.content_diff(old_content.content_id, new_content.content_id, {
    anchor_content_id = anchor and anchor.content_id or nil,
    path = path or "",
    full_file = full_file == true,
  })
end

local function planned_diff(args, plan)
  local path, old_string, new_string = edit_fields(args)
  if not plan then
    -- smelt never prepares calls the provider runs itself; show the replacement alone.
    return smelt.layout.diff({ old = old_string, new = new_string, path = path })
  end
  if plan.err then
    return nil
  end
  return smelt.layout.diff({
    old = plan.old_content,
    new = plan.new_content,
    path = path,
    anchor = old_string,
    full_file = true,
  })
end

local function planned_output(args, plan)
  if not plan or plan.err then
    return nil
  end

  return {
    content = "",
    is_error = false,
    metadata = {
      path = args.file_path or "",
    },
    display_content = {
      old_content = plan.old_content,
      new_content = plan.new_content,
    },
  }
end

local function line_label(count, label)
  return tostring(count) .. " " .. label .. (count == 1 and "" or "s")
end

local function replacement_line_detail(block)
  local args = block.args or {}
  if args.edits then return line_label(#args.edits, "edit") end
  local old = argument_field(block, "old_string")
  local new = argument_field(block, "new_string")
  local old_lines = (old and old.content_lines) or smelt.text.line_count(args.old_string or "")
  local new_lines = (new and new.content_lines) or smelt.text.line_count(args.new_string or "")
  return line_label(old_lines, "old line") .. ", " .. line_label(new_lines, "new line")
end

smelt.transcript.register_tool("edit_file", {
  denied = "not written",
  draft = function(block)
    local old = argument_field(block, "old_string")
    local new = argument_field(block, "new_string")
    if not old or not old.complete or not new or (new.content_bytes == 0 and not new.complete) then
      return nil
    end
    local path = (block.args or {}).file_path or ""
    local body
    if new.complete then
      body = retained_diff(old, new, path, nil, false)
    elseif new.content_id then
      -- An unfinished replacement cannot establish which old lines are deleted.
      body = smelt.layout.content(new.content_id, { format = "file", path = path })
    end
    return body
  end,
  body = function(block, ctx, opts)
    if block.output and block.output.is_error then
      return transcript_defaults.render_tool_output_tail(block.output, ctx, opts)
    end
    local args = block.args or {}
    local output = block.output or block.preview_output
    local fields = output and output.content_fields
    local meta = output and output.metadata
    if not fields then return nil end
    return retained_diff(
      fields.old_content,
      fields.new_content,
      (meta and meta.path) or args.file_path or "",
      argument_field(block, "old_string"),
      true
    )
  end,
  compact = function(block, ctx)
    if block.output and block.output.is_error then
      return transcript_defaults.render_tool_output_tail(block.output, ctx, {
        rows = (ctx and ctx.limits and ctx.limits.collapsed_error_rows) or 4,
        keep = "head",
        marker = "below",
      })
    end
    return replacement_line_detail(block)
  end,
})

local def = __smelt_internal.tools.native("edit_file")
def.summary = function(args, ctx)
  return smelt.tools.path_summary(args.file_path or "", ctx)
end
def.draft_error = function(args)
  return args.file_path and __smelt_internal.fs.__staleness_error(args.file_path, "file")
end
def.preview = planned_diff
def.preview_output = planned_output
smelt.tools.register(def)
