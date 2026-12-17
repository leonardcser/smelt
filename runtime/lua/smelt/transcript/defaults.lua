smelt.transcript = smelt.transcript or {}

local M = {}

local layout = smelt.layout
local is_layout_node = __smelt_internal.layout.__is_node

local preferences = smelt.settings and smelt.settings.transcript
if preferences and preferences.show_timestamps == nil then
  preferences.show_timestamps = true
end

local status_hl = {
  drafting = "SmeltToolPending",
  pending = "SmeltToolPending",
  ok = "SmeltSuccess",
  err = "ErrorMsg",
  denied = "ErrorMsg",
  confirm = "SmeltAccent",
}

-- A call that left work in the background shows that work's state.
local background_hl = {
  completed = status_hl.ok,
  failed = status_hl.err,
  stopped = status_hl.err,
}

local NO_PRESENTATION = {}

local function tool_presentation(block, presentation)
  if presentation ~= nil then return presentation end
  return smelt.transcript.get_tool_presentation(block.name or "") or NO_PRESENTATION
end

local function presentation_result_error(block, field, expected, value)
  error(
    "smelt.transcript tool presentation `" .. (block.name or "tool") .. "`." .. field
      .. " returned " .. type(value) .. "; expected " .. expected,
    3
  )
end

local function require_layout_result(block, field, value, allow_nil)
  if value == nil and allow_nil then return value end
  if not is_layout_node(value) then
    local expected = "smelt.layout.Node"
    if allow_nil then expected = expected .. " or nil" end
    presentation_result_error(block, field, expected, value)
  end
  return value
end

local title_result_expected = "string, styled-lines table, or nil"

local function require_title_result(block, value)
  if value == nil or type(value) == "string" then return value end
  if type(value) ~= "table" then
    presentation_result_error(block, "title", title_result_expected, value)
  end
  for _, line in ipairs(value) do
    if type(line) ~= "string" and type(line) ~= "table" then
      presentation_result_error(block, "title", title_result_expected, value)
    end
    if type(line) == "table" then
      for _, span in ipairs(line) do
        if type(span) ~= "string" and type(span) ~= "table" then
          presentation_result_error(block, "title", title_result_expected, value)
        end
        if type(span) == "table" then
          local text = span.text
          if text == nil then text = span[1] end
          if text ~= nil and type(text) ~= "string" then
            presentation_result_error(block, "title", title_result_expected, value)
          end
        end
      end
    end
  end
  return value
end

function M.display_count_text(block, opts)
  opts = opts or {}
  local output = block and block.output or {}
  local metadata = output.metadata or {}
  local display_count = metadata.display_count
  if type(display_count) ~= "table" then display_count = {} end
  local count = tonumber(display_count.value)
  if count == nil then count = tonumber(opts.count) or 0 end
  local unit = display_count.unit or opts.unit or "item"
  local plural = display_count.plural or opts.plural
  if plural == nil then
    if unit == "match" then
      plural = "matches"
    else
      plural = unit .. "s"
    end
  end
  return count .. " " .. (count == 1 and unit or plural)
end

function M.render_display_count(block, opts)
  return layout.text(M.display_count_text(block, opts))
end

local function render_tool_header(block, ctx, presentation)
  if presentation.title then
    local title = require_title_result(block, presentation.title(block, ctx))
    if title ~= nil then block = setmetatable({ summary = title }, { __index = block }) end
  end
  return smelt.transcript.render_part("tool_header", block, ctx)
end

local block_parts = {
  group = true, tool = true, user = true, assistant = true, thinking = true,
  exec = true, mode = true, delivery = true, compacted = true,
  compaction_preview = true, code = true,
}

--- Render a semantic block through its composed renderer part. A pending
--- block renders dimmed until it joins history.
---@type fun(block: smelt.transcript.Block, ctx: smelt.transcript.Context): smelt.layout.Node
function M.render(block, ctx)
  block = block or {}
  local node = smelt.transcript.render_part(block_parts[block.kind] and block.kind or "unknown", block, ctx)
  if block.pending then return layout.style(node, { dim = true }) end
  return node
end

function M.render_group(group, ctx)
  if ctx.view_state == "expanded" or group.view_state == "expanded" then
    return M.render_group_children(group, ctx)
  end
  return layout.vbox({
    smelt.transcript.render_part("group_header", group, ctx),
    smelt.transcript.render_part("group_preview", group, ctx),
  })
end

--- Render a tool block for the current transcript view state.
---@type fun(block: smelt.transcript.Block, ctx: smelt.transcript.Context): smelt.layout.Node
function M.render_tool(block, ctx)
  local presentation = tool_presentation(block)
  if ctx and ctx.part == "tool_header" then return render_tool_header(block, ctx, presentation) end
  if presentation.render then
    local rendered = presentation.render(block, ctx, presentation)
    return require_layout_result(block, "render", rendered, false)
  end
  if ctx and ctx.view_state == "collapsed" then
    return M.render_tool_summary(block, ctx, presentation)
  end
  return M.render_tool_full(block, ctx, presentation)
end

local function render_tool_error_summary(block, ctx, presentation)
  return layout.vbox({
    render_tool_header(block, ctx, presentation),
    layout.gutter(
      M.render_tool_output_tail(block.output, ctx, {
        rows = (ctx and ctx.limits and ctx.limits.collapsed_error_rows) or 4,
        keep = "head",
        marker = "below",
      }),
      { text = "  " }
    ),
  })
end

-- Says that a call was denied, what that left undone, and the user's reason.
local function denial(block, presentation)
  local text = "denied" .. (presentation.denied and ", " .. presentation.denied or "")
  local reason = block.user_message
  if reason and reason ~= "" then text = text .. ": " .. reason end
  return layout.gutter(layout.text(text, { style = "ErrorMsg" }), { text = "  " })
end

--- Whether the call's work continues in the background. The header marks
--- such calls and their launch note stays with the model.
---@type fun(block: smelt.transcript.Block): boolean
function M.in_background(block)
  return block ~= nil and block.background == true
end

--- Render a compact tool summary: header plus an optional detail line.
---@type fun(block: smelt.transcript.Block, ctx: smelt.transcript.Context, presentation?: smelt.transcript.ToolPresentation): smelt.layout.Node
function M.render_tool_summary(block, ctx, presentation)
  presentation = tool_presentation(block, presentation)
  if M.in_background(block) then return render_tool_header(block, ctx, presentation) end
  if block.status == "denied" then
    return layout.vbox({ render_tool_header(block, ctx, presentation), denial(block, presentation) })
  end
  local detail = M.tool_collapsed_detail(block, ctx, presentation)
  local no_detail = detail == nil or detail == ""
  local output = block.output
  if no_detail and output and output.is_error then
    return render_tool_error_summary(block, ctx, presentation)
  end

  local header = render_tool_header(block, ctx, presentation)
  if no_detail then return header end
  local detail_layout = detail
  if type(detail) == "string" then
    detail_layout = layout.runs({ { { text = detail, style = { dim = true } } } })
  end
  return layout.vbox({
    header,
    layout.gutter(detail_layout, { text = "  " }),
  })
end

--- Render a full tool block using the current generic primitives and explicit item
--- construction. A block awaiting permission renders its compact summary: the
--- permission dialog already shows the full preview.
---@type fun(block: smelt.transcript.Block, ctx: smelt.transcript.Context, presentation?: smelt.transcript.ToolPresentation): smelt.layout.Node
function M.render_tool_full(block, ctx, presentation)
  presentation = tool_presentation(block, presentation)
  if block.status == "confirm" then
    return M.render_tool_summary(block, ctx, presentation)
  end
  local items = {}
  items[#items + 1] = render_tool_header(block, ctx, presentation)
  if M.in_background(block) then
    -- The launch note stays with the model, so only what the body shows of
    -- the call itself remains.
    if presentation.body then
      local body = M.render_tool_body(setmetatable({ output = false }, { __index = block }), ctx, nil, presentation)
      if body then items[#items + 1] = body end
    end
    return layout.vbox(items)
  end

  if block.status == "denied" then
    items[#items + 1] = denial(block, presentation)
  elseif block.user_message and block.user_message ~= "" then
    items[#items + 1] = layout.gutter(
      layout.text(block.user_message),
      { text = "  " }
    )
  end

  local body = M.render_tool_body(block, ctx, nil, presentation)
  if body then items[#items + 1] = body end

  return layout.vbox(items)
end

local tool_header_lines
local tool_header_rest_prefix
local tool_header_prefix

local months = { "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec" }

-- Milliseconds from `now_ms`, whose calendar fields are `current`, to the
-- next local midnight, or to the next new year with `year_only`.
local function boundary_after_ms(current, now_ms, year_only)
  local boundary
  if year_only then
    boundary = smelt.time.from_date({ year = current.year + 1, month = 1, day = 1 })
  else
    boundary = smelt.time.from_date({ year = current.year, month = current.month, day = current.day + 1 })
  end
  if not boundary or boundary <= now_ms then return nil end
  return boundary - now_ms
end

--- Return the visible timestamp and its next adaptive-date refresh delay.
--- Visibility and formatting are shared by user messages and tool headers.
function M.timestamp(timestamp_ms, now_ms)
  local settings = smelt.settings and smelt.settings.transcript
  if settings and settings.show_timestamps == false then return nil, nil end

  timestamp_ms = tonumber(timestamp_ms)
  local current_ms = tonumber(now_ms)
  if not timestamp_ms or not current_ms then return nil, nil end
  local at = smelt.time.date({ at = timestamp_ms })
  local current = smelt.time.date({ at = current_ms })
  if not at or not current then return nil, nil end
  if at.year == current.year and at.month == current.month and at.day == current.day then
    return smelt.time.format("%H:%M:%S", { at = timestamp_ms }), boundary_after_ms(current, current_ms, false)
  end

  local date_and_time = months[at.month] .. " " .. smelt.time.format("%d %H:%M:%S", { at = timestamp_ms })
  if at.year == current.year then
    return date_and_time, boundary_after_ms(current, current_ms, true)
  end
  return at.year .. " " .. date_and_time, nil
end

local function elapsed_text(elapsed_ms)
  local ms = tonumber(elapsed_ms)
  if not ms or ms < 1000 then return nil end
  if ms < 10000 then
    return string.format("%.1fs", ms / 1000)
  end
  local seconds = math.floor(ms / 1000)
  if seconds < 60 then return tostring(seconds) .. "s" end
  if seconds < 3600 then return tostring(math.floor(seconds / 60)) .. "m" .. tostring(seconds % 60) .. "s" end
  return tostring(math.floor(seconds / 3600)) .. "h" .. tostring(math.floor((seconds % 3600) / 60)) .. "m"
end

--- Render tool header content without row chrome. Timestamps, duration, row caps
--- and refresh metadata stay with the content when a plugin replaces the chrome.
---@type fun(block: smelt.transcript.Block, ctx: smelt.transcript.Context): smelt.layout.Node
function M.render_tool_header_content(block, ctx)
  ctx = ctx or {}
  local status = block.status or "pending"
  local lines, tail, has_summary = tool_header_lines(block, status)
  -- Background work that still runs counts from the call's start.
  local running = block.kind ~= "group" and block.background_state == "running"
    and block.called_at_ms ~= nil and ctx.now_ms ~= nil
  local elapsed_ms = running and math.max(0, ctx.now_ms - block.called_at_ms) or block.elapsed_ms
  local duration = status ~= "confirm" and elapsed_text(elapsed_ms) or nil
  if duration then
    local first = lines[1] or {}
    first[#first + 1] = { text = "  " .. duration, selectable = false, style = { dim = true } }
    lines[1] = first
  end

  local header = layout.runs(lines)
  local called_at, called_at_refresh = M.timestamp(block.called_at_ms, ctx.now_ms)
  if called_at then
    header = layout.hbox({
      { header, weight = 1, copy_owner = true },
      {
        layout.line({ { text = "  " .. called_at, selectable = false, style = { dim = true } } }),
        fit = true,
      },
    })
  end
  local limits = ctx.limits or {}
  local header_rows = limits.tool_header_rows
  if ctx.view_state == "collapsed" then header_rows = limits.collapsed_header_rows or 4 end
  if header_rows then
    header = layout.cap(header, { rows = header_rows, keep = "head", marker = "below" })
  end
  header = layout.row_prefix(header, {
    first = tool_header_prefix(block, tail, has_summary),
    rest = tool_header_rest_prefix(block, tail),
  })
  local refresh_after = called_at_refresh
  local tick
  if block.elapsed_active and status ~= "confirm" then
    tick = 100
  elseif running then
    -- Tenths show under ten seconds, then whole seconds.
    tick = elapsed_ms < 10000 and 100 or 1000 - elapsed_ms % 1000
  end
  if tick then refresh_after = refresh_after and math.min(refresh_after, tick) or tick end
  if refresh_after then header = layout.refresh(header, { after_ms = refresh_after }) end
  return header
end

--- Compose status chrome around the semantic tool label, summary and timings.
---@type fun(block: smelt.transcript.Block, ctx: smelt.transcript.Context): smelt.layout.Node
function M.render_tool_header(block, ctx)
  local hl = background_hl[block.background_state] or status_hl[block.status or "pending"]
  if block.background_state == "running" then
    hl = tool_presentation(block).background_hl or "SmeltProcess"
  end
  local marker = { text = "*", style = hl }
  return layout.row_prefix(smelt.transcript.render_part("tool_header_content", block, ctx), {
    first = { marker, { text = " ", style = { dim = true } } },
    rest = { { text = "  ", selectable = false, style = { dim = true } } },
  })
end

local function copy_table(t)
  local out = {}
  for k, v in pairs(t) do
    if type(v) == "table" then
      out[k] = copy_table(v)
    else
      out[k] = v
    end
  end
  return out
end

local function copy_span(span)
  if type(span) == "string" then return { text = span } end
  if type(span) ~= "table" then return { text = tostring(span or "") } end
  return copy_table(span)
end

local function span_text(span)
  if type(span) == "string" then return span end
  if type(span) ~= "table" then return tostring(span or "") end
  return span.text or ""
end

local function has_text(spans)
  for _, span in ipairs(spans) do
    if span_text(span) ~= "" then return true end
  end
  return false
end

local function summary_lines(summary)
  if summary == nil then return {} end
  if type(summary) == "string" then
    if summary == "" then return {} end
    local out = {}
    for line in (summary .. "\n"):gmatch("([^\n]*)\n") do
      out[#out + 1] = { { text = line } }
    end
    return out
  end
  if type(summary) ~= "table" then return {} end

  local out = {}
  for _, line in ipairs(summary) do
    local spans = {}
    if type(line) == "string" then
      spans[#spans + 1] = { text = line }
    elseif type(line) == "table" then
      for _, span in ipairs(line) do
        spans[#spans + 1] = copy_span(span)
      end
    end
    out[#out + 1] = spans
  end
  return out
end

local function display_width(s)
  if smelt.text and smelt.text.width then
    local ok, width = pcall(smelt.text.width, s)
    if ok and type(width) == "number" then return width end
  end
  return #s
end

function tool_header_prefix(block, tail, has_summary)
  local tool_name = block.name or "tool"
  local spans = {}
  -- A provider's native tools arrive as `provider/Name`; smelt names never hold `/`.
  local provider, name = tool_name:match("^([^/]+/)(.+)$")
  if provider then
    spans[#spans + 1] = { text = provider, style = { dim = true, italic = true } }
    spans[#spans + 1] = { text = name, style = { dim = true } }
  else
    spans[#spans + 1] = { text = tool_name, style = { dim = true } }
  end
  if tail then spans[#spans + 1] = { text = " ", selectable = has_summary } end
  return spans
end

--- Indent for the header rows after the first, as wide as the first row's prefix.
function tool_header_rest_prefix(block, tail)
  local width = display_width((block.name or "tool") .. (tail and " " or ""))
  return { { text = string.rep(" ", width), selectable = false, style = { dim = true } } }
end

function tool_header_lines(block, status)
  local lines = summary_lines(block.summary)
  local suffix = {}

  if lines[1] then
    local first = lines[1]
    local trailing = {}
    while #first > 0 and first[#first].title_suffix do
      local span = table.remove(first)
      local text = span_text(span):gsub("^%s+", ""):gsub("%s+$", "")
      if status == "pending" and text ~= "" then
        span.text = text
        trailing[#trailing + 1] = span
      end
    end
    for i = #trailing, 1, -1 do
      suffix[#suffix + 1] = trailing[i]
    end
  end

  if #lines == 0 then lines[1] = {} end
  local first = lines[1]
  local has_summary = has_text(first)
  local tail = has_summary or #suffix > 0
  if #suffix > 0 then
    if has_summary then
      first[#first + 1] = { text = "  ", selectable = false, style = { dim = true } }
    end
    for i, span in ipairs(suffix) do
      if i > 1 then first[#first + 1] = { text = " ", selectable = false, style = { dim = true } } end
      local copy = copy_span(span)
      copy.selectable = false
      local style = type(copy.style) == "table" and copy_table(copy.style) or { hl_group = copy.style }
      if style.dim == nil then style.dim = true end
      copy.style = style
      first[#first + 1] = copy
    end
  end

  return lines, tail, has_summary
end

--- Return a compact tool detail for collapsed tool blocks.
---@type fun(block: smelt.transcript.Block, ctx: smelt.transcript.Context, presentation?: smelt.transcript.ToolPresentation): string|smelt.layout.Node|nil
function M.tool_collapsed_detail(block, ctx, presentation)
  presentation = tool_presentation(block, presentation)
  if not presentation.compact then return nil end
  local detail = presentation.compact(block, ctx)
  if detail ~= nil and type(detail) ~= "string" and not is_layout_node(detail) then
    presentation_result_error(block, "compact", "string, smelt.layout.Node, or nil", detail)
  end
  return detail
end

--- Read/staleness error the tool preflight would report for a streamed draft,
--- once its path argument `path_arg` has finished streaming. `noun` labels the
--- entity in the message (`"file"` or `"notebook"`).
---@type fun(block: smelt.transcript.Block, path_arg: string, noun: string): string|nil
function M.unread_file_error(block, path_arg, noun)
  for _, field in ipairs(block.argument_fields or {}) do
    if field.name == path_arg then
      if not field.complete then return nil end
      return __smelt_internal.fs.__staleness_error((block.args or {})[path_arg] or "", noun)
    end
  end
  return nil
end

-- Body options whose `width` is computed on first read, so only bodies that
-- read it take on `ctx.width`'s re-render on resize.
local function body_options(ctx, opts)
  local width_opts = {}
  for key, value in pairs(opts or {}) do width_opts[key] = value end
  if rawget(width_opts, "width") ~= nil then return width_opts end
  return setmetatable(width_opts, {
    __index = function(_, key)
      if key ~= "width" then return nil end
      local gutter = rawget(width_opts, "gutter") or "  "
      return math.max(1, ctx.width - smelt.text.width(gutter))
    end,
  })
end

--- Render a tool body. Drafts can provide an explicit best-effort preview;
--- completed tools fall back to raw output or their structured body renderer.
---@type fun(block: smelt.transcript.Block, ctx: smelt.transcript.Context, opts?: smelt.transcript.ToolBodyOptions, presentation?: smelt.transcript.ToolPresentation): smelt.layout.Node|nil
function M.render_tool_body(block, ctx, opts, presentation)
  opts = body_options(ctx, opts)
  presentation = tool_presentation(block, presentation)
  if presentation.output_rows then
    local limits = setmetatable({ tool_output_rows = presentation.output_rows }, { __index = ctx.limits })
    ctx = setmetatable({ limits = limits }, { __index = ctx })
  end
  local renderer = presentation.body
  local draft_renderer = presentation.draft
  if block.draft and draft_renderer then
    -- Native calls skip smelt's preflight, so its errors never apply to them.
    local draft_error = not block.native and presentation.draft_error and presentation.draft_error(block)
    if draft_error then
      return layout.gutter(
        layout.text(draft_error, { style = "ErrorMsg" }),
        { text = opts.gutter or "  " }
      )
    end
    local body = require_layout_result(block, "draft", draft_renderer(block, ctx, opts), true)
    if body == nil then return nil end
    return layout.gutter(body, { text = opts.gutter or "  " })
  end

  local output = block.output or block.preview_output or { content_preview = "", is_error = false }
  if renderer then
    local render_block = block
    if not block.output then
      render_block = setmetatable({ output = output }, { __index = block })
    end
    local body = require_layout_result(
      block,
      "body",
      renderer(render_block, ctx, opts),
      true
    )
    if body == nil then return nil end
    return layout.gutter(body, { text = opts.gutter or "  " })
  end

  if block.status == "denied" or not block.output then return nil end
  return M.render_tool_output(block.output, ctx, opts)
end

local function output_total_rows(output)
  local metadata = output and output.metadata
  local display_count = type(metadata) == "table" and metadata.display_count or nil
  if type(display_count) ~= "table" then return nil end
  local unit = display_count.unit
  if unit ~= "line" and unit ~= "lines" then return nil end
  return tonumber(display_count.value)
end

local function output_syntax(output)
  local metadata = output and output.metadata
  if type(metadata) ~= "table" then return nil end
  local syntax = metadata.syntax or metadata.lang or metadata.language
  if type(syntax) ~= "string" or syntax == "" then return nil end
  return syntax
end

--- Render raw tool output without gutter using generic layout primitives: text/runs and
--- a rendered-row cap. Body renderers use this for expanded/tail previews.
---@type fun(output: smelt.transcript.ToolOutput?, ctx: smelt.transcript.Context?, opts: table?): smelt.layout.Node
function M.render_tool_output_tail(output, ctx, opts)
  opts = opts or {}
  ctx = ctx or {}
  local limits = ctx.limits or {}
  local is_error = output and output.is_error == true
  local rows = opts.rows or limits.tool_output_rows or 20
  local style = opts.style or (is_error and "ErrorMsg" or nil)
  local lang = not style and output_syntax(output) or nil

  local body
  if output and output.content_id then
    body = layout.content(output.content_id, lang and { format = "code", lang = lang }
      or { format = "text", style = style, ansi = true })
  else
    body = layout.text((output and output.content_preview) or "", { style = style, ansi = true })
  end

  return layout.cap(
    body,
    {
      rows = rows,
      keep = opts.keep or "tail",
      marker = opts.marker or "above",
      total_rows = opts.total_rows or output_total_rows(output) or (output and output.content_lines),
    }
  )
end

--- Render raw tool output using generic layout primitives: text, gutter, and a
--- rendered-row cap. Error output uses `ErrorMsg`; success output remains dimmed
--- by the text primitive's no-highlight fallback.
---@type fun(output: smelt.transcript.ToolOutput?, ctx: smelt.transcript.Context?, opts: table?): smelt.layout.Node
function M.render_tool_output(output, ctx, opts)
  opts = opts or {}
  return layout.gutter(
    M.render_tool_output_tail(output, ctx, opts),
    { text = opts.gutter or "  " }
  )
end

--- Render a user panel with a timestamp in its top padding row.
---@type fun(block: smelt.transcript.Block, ctx: smelt.transcript.Context): smelt.layout.Node
function M.render_user(block, ctx)
  local text = smelt.transcript.render_part("user_content", block, ctx)
  local timestamp, refresh_after = M.timestamp(block.sent_at_ms, ctx and ctx.now_ms)
  if not timestamp then
    return layout.panel(text, { style = "SmeltUserBg", padding = 1 })
  end

  local empty = layout.line({})
  local header = layout.hbox({
    { empty, weight = 1 },
    {
      layout.line({ { text = timestamp, style = "SmeltUserTimestamp", selectable = false } }),
      fit = true,
      copy_owner = true,
    },
  })
  local body = layout.hbox({
    { empty, cols = 1 },
    { text, weight = 1, copy_owner = true },
    { empty, cols = 1 },
  })
  local panel = layout.panel(layout.vbox({ header, body, empty }), { style = "SmeltUserBg", padding = 0 })
  if refresh_after then panel = layout.refresh(panel, { after_ms = refresh_after }) end
  return panel
end

--- Render user text.
---@type fun(block: smelt.transcript.Block, ctx: smelt.transcript.Context): smelt.layout.Node
function M.render_user_content(block, ctx)
  local _ = ctx
  return layout.runs(block.user_lines or block.text or "")
end

--- Render LLM-authored Markdown with the shared transcript Markdown path.
---@type fun(content: string?, opts: table?): smelt.layout.Node
function M.render_llm_markdown(content, opts)
  return layout.markdown(content or "", opts or {})
end

--- Render capped LLM-authored Markdown for tool bodies and other long outputs.
---@type fun(content: string?, ctx: smelt.transcript.Context?, opts: table?): smelt.layout.Node
function M.render_llm_markdown_tail(content, ctx, opts)
  opts = opts or {}
  ctx = ctx or {}
  local limits = ctx.limits or {}
  local markdown_opts = opts.markdown or {
    dim = opts.dim,
    italic = opts.italic,
  }
  return layout.cap(
    M.render_llm_markdown(content, markdown_opts),
    {
      rows = opts.rows or limits.tool_output_rows or 20,
      keep = opts.keep or "tail",
      marker = opts.marker or "above",
      total_rows = opts.total_rows,
    }
  )
end

--- Render assistant text.
---@type fun(block: smelt.transcript.Block, ctx: smelt.transcript.Context): smelt.layout.Node
function M.render_assistant(block, ctx)
  local _ = ctx
  if block.content_id then
    return layout.content(block.content_id, { format = "markdown" })
  end
  return M.render_llm_markdown(block.content_preview or "")
end

--- Render thinking for the current transcript view state.
---@type fun(block: smelt.transcript.Block, ctx: smelt.transcript.Context): smelt.layout.Node
function M.render_thinking(block, ctx)
  if ctx and ctx.view_state == "collapsed" then
    return M.render_thinking_summary(block, ctx)
  elseif ctx and ctx.view_state == "peek" then
    return M.render_thinking_peek(block, ctx)
  end
  return M.render_thinking_full(block, ctx)
end

local function thinking_content_layout(block, include_summary_history)
  local items = {}
  local titles = include_summary_history and block.summary_titles or nil
  if titles and #titles > 0 then
    for _, title in ipairs(titles) do
      items[#items + 1] = layout.markdown("**" .. title .. "**")
    end
  elseif block.title and block.title ~= "" then
    items[#items + 1] = layout.markdown("**" .. block.title .. "**")
  end
  if block.content_id then
    items[#items + 1] = layout.content(block.content_id, { format = "markdown" })
  elseif block.content_preview and block.content_preview ~= "" then
    items[#items + 1] = M.render_llm_markdown(block.content_preview)
  end
  if #items == 0 then
    items[1] = layout.markdown(block.thinking_summary or "thinking (0 lines)", { inline = true })
  end
  return layout.style(layout.vbox(items), {
    dim = true,
    italic = true,
  })
end

--- Render the full thinking block with the current gutter.
---@type fun(block: smelt.transcript.Block, ctx: smelt.transcript.Context): smelt.layout.Node
function M.render_thinking_full(block, ctx)
  local _ = ctx
  return layout.gutter(
    thinking_content_layout(block, true),
    { text = "│ ", styled = true }
  )
end

--- Render a compact live preview of thinking: first rendered row, omitted rows, tail.
---@type fun(block: smelt.transcript.Block, ctx: smelt.transcript.Context): smelt.layout.Node
function M.render_thinking_peek(block, ctx)
  return layout.gutter(
    layout.cap(thinking_content_layout(block, false), {
      rows = (ctx and ctx.limits and ctx.limits.thinking_peek_rows) or 4,
      keep = "head_tail",
      head_rows = (ctx and ctx.limits and ctx.limits.thinking_peek_head_rows) or 1,
      marker = "middle",
      total_rows = block.content_lines,
    }),
    { text = "│ ", styled = true }
  )
end

--- Render a compact thinking summary.
---@type fun(block: smelt.transcript.Block, ctx: smelt.transcript.Context): smelt.layout.Node
function M.render_thinking_summary(block, ctx)
  local _ = ctx
  return layout.gutter(
    layout.style(
      layout.markdown(block.thinking_summary or "thinking (0 lines)", {
        inline = true,
      }),
      {
        dim = true,
        italic = true,
      }
    ),
    { text = "│ ", styled = true }
  )
end

--- Render an exec block.
---@type fun(block: smelt.transcript.Block, ctx: smelt.transcript.Context): smelt.layout.Node
function M.render_exec(block, ctx)
  ctx = ctx or {}
  local items = {}
  local command_spans = block.command_spans or {
    { text = "!", style = { fg = "SmeltExecPrefix", bold = true } },
    { text = block.command or "", style = { bold = true } },
  }
  items[#items + 1] = layout.panel(
    layout.runs({ command_spans }),
    { style = "SmeltUserBg", padding = 1 }
  )
  if block.output_id then
    local limits = ctx.limits or {}
    items[#items + 1] = layout.gutter(
      layout.cap(
        layout.content(block.output_id, { format = "text", ansi = true }),
        {
          rows = limits.tool_output_rows or 20,
          keep = "tail",
          marker = "above",
          total_rows = block.output_lines,
        }
      ),
      { text = "  ", styled = true }
    )
  end
  return layout.vbox(items)
end

--- Render a mode note.
---@type fun(block: smelt.transcript.Block, ctx: smelt.transcript.Context): smelt.layout.Node
function M.render_mode(block, ctx)
  local _ = ctx
  local hl = block.hl_group or "SmeltModeDefault"
  return layout.line({
    { text = block.icon or "", style = { fg = hl } },
    { text = block.text or "", style = { fg = hl, italic = true } },
  })
end

--- The highlight group of deliveries of `run`, or `ErrorMsg` when one failed.
---@param run? "process"|"monitor"|"agent"
---@param failed? boolean
---@return string
function M.delivery_hl(run, failed)
  if failed then return "ErrorMsg" end
  return run == "agent" and "SmeltAgent" or "SmeltProcess"
end

--- Render what joined the conversation on its own: what it is, with where it
--- came from in bold, then its body. Output of background work keeps its
--- tail when peeked; an agent's message keeps its head.
---@type fun(block: smelt.transcript.Block, ctx: smelt.transcript.Context): smelt.layout.Node
function M.render_delivery(block, ctx)
  local hl = M.delivery_hl(block.run, block.failed)
  local header = layout.runs({ block.source and block.source ~= "" and {
    { text = block.event == "agent_message" and "← " or block.source_before or "", style = { fg = hl, italic = true } },
    { text = block.source, style = { fg = hl, italic = true, bold = true } },
    { text = block.source_after or "", style = { fg = hl, italic = true } },
  } or { { text = block.text or "", style = { fg = hl, italic = true } } } })
  if not block.output_id then return header end
  if ctx and ctx.view_state == "collapsed" then
    local count = block.output_lines or 0
    return layout.vbox({
      header,
      layout.gutter(layout.line({ {
        text = tostring(count) .. (count == 1 and " line" or " lines"),
        style = { dim = true },
        selectable = false,
      } }), { text = "  " }),
    })
  end

  local output = block.run ~= "agent"
  local body = output and layout.content(block.output_id, { format = "text", ansi = true })
    or layout.content(block.output_id, { format = "markdown", dim = true })
  if ctx and ctx.view_state == "peek" then
    body = layout.cap(body, {
      rows = (ctx.limits and ctx.limits.tool_output_rows) or 20,
      keep = output and "tail" or "head",
      marker = output and "above" or "below",
      total_rows = block.output_lines,
    })
  end
  return layout.vbox({ header, layout.gutter(body, { text = "  " }) })
end

local function render_compaction_summary(label, block, ctx)
  local separator = layout.separator({ label = label, style = { dim = true }, selectable = true })
  if ctx and ctx.view_state == "collapsed" then return separator end

  local items = { separator }
  if block.summary and block.summary ~= "" then
    local summary = layout.markdown(block.summary, { dim = true })
    if ctx and ctx.view_state == "peek" then
      summary = layout.cap(summary, {
        rows = (ctx and ctx.limits and ctx.limits.compacted_peek_rows) or 4,
        keep = "tail",
        marker = "above",
      })
    end
    items[#items + 1] = summary
  end
  -- Repeat, dimmed, what the model still receives verbatim after the summary,
  -- drawn like the original entries; tool calls show their collapsed header.
  local kept_ctx = setmetatable({ view_state = "collapsed" }, { __index = ctx })
  for _, kept in ipairs(block.kept or {}) do
    items[#items + 1] = layout.line({})
    items[#items + 1] = layout.style(M.render(kept, kept_ctx), { dim = true })
  end
  if block.kind == "compacted" then
    items[#items + 1] = layout.separator({ style = { dim = true }, selectable = true })
  end
  return layout.vbox(items)
end

--- Render a compacted-history marker.
---@type fun(block: smelt.transcript.Block, ctx: smelt.transcript.Context): smelt.layout.Node
function M.render_compacted(block, ctx)
  return render_compaction_summary(" compacted ", block, ctx)
end

--- Render an in-flight compaction summary preview.
---@type fun(block: smelt.transcript.Block, ctx: smelt.transcript.Context): smelt.layout.Node
function M.render_compaction_preview(block, ctx)
  return render_compaction_summary(" compacting ", block, ctx)
end

--- Render a code block with syntax highlighting.
---@type fun(block: smelt.transcript.Block, ctx: smelt.transcript.Context): smelt.layout.Node
function M.render_code(block, ctx)
  local _ = ctx
  return layout.code(block.content or "", { lang = block.lang or "" })
end

--- Render unknown block kinds without failing the transcript.
---@type fun(block: smelt.transcript.Block, ctx: smelt.transcript.Context): smelt.layout.Node
function M.render_unknown(block, ctx)
  local _ = ctx
  return layout.text(block.content or block.text or block.summary or "")
end

--- Semantic transcript group snapshot passed to default renderer helpers.
---@class smelt.transcript.Group
---@field id? integer Stable render-plan group id.
---@field name? string Group spec name.
---@field title? string Optional display title.
---@field view_state? string Current group view state.
---@field children? smelt.transcript.GroupChild[] Ordered bounded child presentation metadata.

--- Return bounded child presentation metadata for a transcript group.
---@type fun(group: smelt.transcript.Group): smelt.transcript.GroupChild[]
function M.group_children(group)
  return group.children or {}
end

--- True when a grouped child represents a failed or denied tool result.
---@type fun(child: smelt.transcript.GroupChild): boolean
function M.child_failed(child)
  return child.status == "err"
    or child.status == "denied"
    or (child.output and child.output.is_error == true)
end

--- Compute tool metadata once for the group and its composed parts.
function M.prepare_group(group)
  local tools, errors, denied = {}, 0, 0
  local status, background, latest = "ok", nil, nil
  for _, child in ipairs(M.group_children(group)) do
    if child.kind == "tool" then
      tools[#tools + 1] = child
      if child.status == "denied" then
        denied = denied + 1
      elseif M.child_failed(child) then
        errors = errors + 1
      elseif child.status == "pending" or child.status == "drafting" then
        status = "pending"
      elseif child.status == "confirm" and status == "ok" then
        status = "confirm"
      end
      if child.background_state == "running" then background = "running" end
      local time = tonumber(child.called_at_ms)
      if time and (not latest or time > latest) then latest = time end
    end
  end
  group.tools, group.errors, group.denied = tools, errors, denied
  group.status = errors + denied > 0 and "err" or status
  group.background_state, group.called_at_ms = background, latest
end

--- Compose independently retained child layouts for an expanded group.
---@type fun(group: smelt.transcript.Group, ctx: smelt.transcript.Context): smelt.layout.Node
function M.render_group_children(group, ctx)
  local _ = group
  local _ctx = ctx
  return layout.group_children()
end

package.loaded["smelt.transcript.defaults"] = M

return M
