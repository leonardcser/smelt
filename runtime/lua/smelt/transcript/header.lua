-- Sources own the text. The header owns spacing, folding and refresh scheduling.
local defaults = require("smelt.transcript.defaults")
local Registry = require("smelt.ui.registry")
local layout = smelt.layout
local M = {}

local header = {}
M.sources = header

local builtins = {}
local sections = { above = true, marker = true, prefix = true, tail = true, annotation = true, right = true }
-- Resolve scopes on registration, not for every row in the transcript.
local sources = Registry.new()
local global, scoped
local function resolve(tool, overrides)
  local list = {}
  for _, entry in ipairs(sources) do
    local use = entry.tool == tool or (not entry.tool and not overrides[entry.id])
    if use and entry.render then list[#list + 1] = entry end
  end
  return list
end

function sources.invalidate()
  global, scoped = resolve(nil, {}), {}
  for _, entry in ipairs(sources) do
    if entry.tool then
      local overrides = scoped[entry.tool] or {}
      overrides[entry.id] = true
      scoped[entry.tool] = overrides
    end
  end
  for tool, overrides in pairs(scoped) do scoped[tool] = resolve(tool, overrides) end
  smelt.transcript.invalidate_renderer()
end

local function source_key(name, tool)
  assert(type(name) == "string" and name ~= "" and not name:find("%z"), "header: expected a source name")
  assert(tool == nil or type(tool) == "string" and tool ~= "" and not tool:find("%z"), "header: expected a tool name")
  return (tool or "") .. "\0" .. name
end

function header:add(name, render, opts)
  assert(type(render) == "function", "header:add: expected a source function")
  opts = opts or {}
  local key = source_key(name, opts.tool)
  local builtin = builtins[name]
  local section = opts.section or (builtin and builtin.section) or "annotation"
  assert(sections[section], "header: unknown section " .. tostring(section))
  for k in pairs(opts) do
    assert(k == "section" or k == "tool" or k == "order", "header: unknown option " .. tostring(k))
  end
  return sources:add({
    name = key, id = name, tool = opts.tool, render = render,
    section = section, order = opts.order or (builtin and builtin.order),
  })
end

function header:remove(name, opts)
  for key in pairs(opts or {}) do assert(key == "tool", "header: unknown option " .. tostring(key)) end
  local tool = opts and opts.tool
  local key = source_key(name, tool)
  if tool then
    sources:remove(key)
    -- An empty scoped entry also hides the global source.
    sources:add({ name = key, id = name, tool = tool })
  else
    for i = #sources, 1, -1 do
      if sources[i].id == name then sources:remove(sources[i].name) end
    end
  end
end

function header:clear()
  for i = #sources, 1, -1 do sources:remove(sources[i].name) end
end

function header:builtin(name)
  return builtins[name] and builtins[name].render
end

local function builtin(name, section, render)
  builtins[name] = { render = render, section = section, order = #sources + 1 }
  header:add(name, render)
end

builtin("marker", "marker", defaults.header_marker)
builtin("label", "prefix", defaults.header_label)
builtin("more", "tail", function(ctx)
  local n = ctx.hidden_lines
  if n > 0 then
    return { text = "+" .. n .. (n == 1 and " line" or " lines"), selectable = false, style = { dim = true } }
  end
end)
builtin("suffix", "tail", function(ctx) return ctx.suffix end)
builtin("description", "above", function(ctx)
  local describe = ctx.presentation.description
  local text = describe and describe(ctx.block)
  if not text or text == "" then return end
  return { text = text, selectable = false, style = { dim = true, italic = true } }
end)
builtin("duration", "right", defaults.header_duration)
builtin("timestamp", "right", defaults.header_timestamp)

local function width(spans)
  local cells = 0
  for _, span in ipairs(spans) do cells = cells + smelt.text.width(span.text) end
  return cells
end

local function append(spans, value, gap, section)
  if value == nil or value == "" then return end
  if type(value) == "string" then value = { text = value } end
  if value.text then value = { value } end
  for _, span in ipairs(value) do
    if span.text ~= "" then
      if gap > 0 then
        local style = section == "tail" and { dim = true } or span.style
        spans[#spans + 1] = { text = string.rep(" ", gap), selectable = false, style = style }
        gap = 0
      end
      spans[#spans + 1] = span
    end
  end
end

-- The condensed preset keeps a collapsed call on one line, where the text of
-- its `above` section stands in for the summary.
local function condensed(ctx)
  local settings = smelt.settings and smelt.settings.transcript
  return ctx.view_state == "collapsed" and settings and settings.preset == "condensed"
end

local function prepare_summary(row, context, preview_label)
  local block, presentation = context.block, context.presentation
  local summary, line_count = block.summary, nil
  if preview_label then
    context.status_style = defaults.child_status_hl(block)
    if presentation.fold_summary then
      summary, line_count = block.summary_text, block.summary_lines
    else
      summary = preview_label(block):gsub("[\r\n\t]+", " ")
    end
  end
  row.lines, row.has_text, context.hidden_lines, context.suffix = defaults.header_summary(
    summary, block.status or "pending", presentation.fold_summary, not preview_label and context.view_state == "expanded",
    line_count
  )
  if row.headline then
    row.lines, row.has_text, context.hidden_lines = { row.headline }, true, 0
  elseif preview_label and row.has_text then
    local span = row.lines[1][1]
    span.style, span.syntax = context.status_style, presentation.preview_syntax
  end
end

-- Each renderer requests just the sections it owns. A custom marker can still
-- read summary fields even when middleware has replaced the content renderer.
local function collect(row, block, ctx, preview_label)
  local running = block.kind ~= "group" and block.background_state == "running"
    and block.called_at_ms ~= nil and ctx.now_ms ~= nil
  local context = setmetatable({
    block = block, preview = preview_label ~= nil, running = running,
    elapsed_ms = running and math.max(0, ctx.now_ms - block.called_at_ms) or block.elapsed_ms,
    refresh_after = function(ms) row.refresh = math.min(row.refresh or ms, ms) end,
  }, { __index = function(self, key)
    if key == "presentation" then
      self.presentation = smelt.transcript.get_tool_presentation(block.name or "") or {}
      return rawget(self, key)
    end
    if key == "hidden_lines" or key == "suffix" then
      prepare_summary(row, self, preview_label)
      return rawget(self, key)
    end
    return ctx[key]
  end })
  if row.prefix then prepare_summary(row, context, preview_label) end
  for _, entry in ipairs(scoped[block.name] or global) do
    local section = entry.section
    local spans = row[section]
    if spans then
      local gap = 2
      if section == "prefix" or section == "marker" then gap = #spans > 0 and 1 or 0 end
      if section == "above" and #spans == 0 then gap = 0 end
      if section == "tail" and not row.has_text and #spans == 0 then gap = 0 end
      append(spans, entry.render(context), gap, section)
    end
  end
end

local function prefix(node, spans)
  if #spans == 0 then return node end
  return layout.row_prefix(node, {
    first = spans,
    rest = { { text = string.rep(" ", width(spans)), selectable = false, style = { dim = true } } },
  })
end

local function content(block, ctx, max_rows, preview_label)
  local row = {}
  if condensed(ctx) then
    row.above = {}
    collect(row, block, ctx, preview_label)
    row.headline, row.above = #row.above > 0 and row.above or nil, nil
  end
  row.prefix, row.tail, row.annotation, row.right = {}, {}, {}, {}
  collect(row, block, ctx, preview_label)
  -- Some tools fall back to their name as the entire preview summary.
  local first = row.lines[1][1]
  if preview_label and first and #row.prefix == 1 and row.prefix[1].text == first.text and #row.tail == 0 then
    row.lines, row.has_text = { {} }, false
  end
  if #row.prefix > 0 and (row.has_text or #row.tail > 0 or #row.annotation > 0) then
    table.insert(row.prefix, { text = " ", selectable = row.has_text, style = preview_label and first and first.style or nil })
  end
  if preview_label and ctx.width - width(row.prefix) - width(row.right) - width(row.tail) < 16 then
    row.annotation = {}
  end
  local node = layout.runs(row.lines, { max_rows = max_rows, tail = row.tail, note = row.annotation })
  if #row.right > 0 then
    node = layout.hbox({ { node, weight = 1, copy_owner = true }, { layout.line(row.right), fit = true } })
  end
  node = prefix(node, row.prefix)
  if row.refresh then node = layout.refresh(node, { after_ms = row.refresh }) end
  return node
end

function M.content(block, ctx)
  local limits = ctx.limits or {}
  local rows = limits.tool_header_rows
  if ctx.view_state == "collapsed" then rows = limits.collapsed_header_rows or 2 end
  if ctx.view_state == "peek" then rows = limits.peek_header_rows or 2 end
  return content(block, ctx, rows)
end

function M.render(block, ctx)
  local node = smelt.transcript.render_part("tool_header_content", block, ctx)
  local row = { marker = {} }
  collect(row, block, ctx)
  if #row.marker > 0 then
    table.insert(row.marker, { text = " ", style = { dim = true } })
    node = prefix(node, row.marker)
  end
  if row.refresh then node = layout.refresh(node, { after_ms = row.refresh }) end
  return node
end

-- Render `part`, `tool_header` or `tool_preview`, with its `above` text on a
-- line above it, or in the last `ctx.beside_cols` columns of its row. The text
-- sits outside the part, so a custom renderer keeps it.
function M.compose(part, block, ctx, preview_label)
  local row = { above = {} }
  if not condensed(ctx) then collect(row, block, ctx, preview_label) end
  local above, beside = row.above, ctx.beside_cols
  local node
  if #above == 0 then
    node = smelt.transcript.render_part(part, block, ctx)
  elseif beside then
    local cols = ctx.width - beside
    node = layout.hbox({
      { smelt.transcript.render_part(part, block, setmetatable({ width = cols }, { __index = ctx })), cols = cols, copy_owner = true },
      { layout.gutter(layout.runs({ above }, { max_rows = 1 }), { text = "  " }), cols = beside },
    })
  else
    local rows = ctx.view_state ~= "expanded" and 1 or nil
    node = layout.vbox({ layout.runs({ above }, { max_rows = rows }), smelt.transcript.render_part(part, block, ctx) })
  end
  if row.refresh then node = layout.refresh(node, { after_ms = row.refresh }) end
  return node
end

function M.preview(child, ctx, label)
  return content(child, ctx, 1, label)
end

return M
