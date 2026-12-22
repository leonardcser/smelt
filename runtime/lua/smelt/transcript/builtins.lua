-- Built-in transcript group rules and renderers.

local defaults = require("smelt.transcript.defaults")
local layout = smelt.layout
local header = require("smelt.transcript.header")

local M = {
  render_tool_header = header.render,
  render_tool_header_content = header.content,
}
local BUILTIN_GROUP_PRIORITY = -100
local GROUP_LIST_MAX = 5
-- The latest calls that a folded group lists whether or not others failed.
local GROUP_LATEST = 3
-- From this width, a grouped call has its `above` text at the right of its
-- row, in half of the columns up to a limit.
local GROUP_WIDE_COLS = 110
local GROUP_BESIDE_MAX_COLS = 66

local function failure_suffix(errors, denied)
  local parts = {}
  if errors > 0 then
    parts[#parts + 1] = tostring(errors) .. (errors == 1 and " error" or " errors")
  end
  if denied > 0 then
    parts[#parts + 1] = tostring(denied) .. " denied"
  end
  if #parts == 0 then return "" end
  return " (" .. table.concat(parts, ", ") .. ")"
end

local function tool_group_header(group, ctx)
  local count = #group.tools
  if count == 0 then count = group.child_count or #defaults.group_children(group) end
  local suffix = failure_suffix(group.errors, group.denied)
  local block = setmetatable({
    name = group.group_kind or group.name or "group",
    summary = { {
      { text = "×" .. tostring(count), style = { dim = true }, selectable = false },
      { text = suffix, style = suffix ~= "" and "ErrorMsg" or nil, selectable = false },
    } },
  }, { __index = group })
  return header.compose("tool_header", block, ctx)
end

local function display_path(path)
  if type(path) ~= "string" or path == "" then return nil end
  if smelt.path and smelt.path.display then return smelt.path.display(path) end
  return path
end

local function read_file_label(child)
  local args = child.args or {}
  local content_lines = child.output and child.output.content_lines
  if smelt.tools and smelt.tools.read_file_summary and args.file_path then
    return smelt.tools.read_file_summary(args, content_lines)
  end
  return display_path(args.file_path) or child.summary_text or child.name or "read_file"
end

local function grep_label(child)
  local args = child.args or {}
  local pattern = args.pattern or child.summary_text or ""
  local label = pattern ~= "" and ('"' .. tostring(pattern) .. '"') or "grep"
  if args.path and args.path ~= "" then
    label = label .. " in " .. (display_path(args.path) or tostring(args.path))
  elseif args.glob and args.glob ~= "" then
    label = label .. " glob:" .. tostring(args.glob)
  elseif args.type and args.type ~= "" then
    label = label .. " type:" .. tostring(args.type)
  end
  return label
end

local function glob_label(child)
  local args = child.args or {}
  local label = args.pattern or child.summary_text or ""
  if args.path and args.path ~= "" then label = label .. " in " .. (display_path(args.path) or tostring(args.path)) end
  return label
end

local function tool_group_label(child)
  if child.name == "read_file" then return read_file_label(child) end
  if child.name == "grep" then return grep_label(child) end
  if child.name == "glob" then return glob_label(child) end
  return child.summary_text or ""
end

function M.render_tool_preview(child, ctx)
  return header.preview(child, ctx, tool_group_label)
end

-- The calls a folded group lists, in order: the latest, then earlier ones from
-- the end, failed ones first.
local function listed_calls(tools)
  if #tools <= GROUP_LIST_MAX then return tools end
  local earlier, listed, room = #tools - GROUP_LATEST, {}, GROUP_LIST_MAX - GROUP_LATEST
  for i = earlier + 1, #tools do listed[i] = true end
  for _, failed in ipairs({ true, false }) do
    for i = earlier, 1, -1 do
      if room == 0 then break end
      if defaults.child_failed(tools[i]) == failed then listed[i], room = true, room - 1 end
    end
  end
  local calls = {}
  for i, tool in ipairs(tools) do
    if listed[i] then calls[#calls + 1] = tool end
  end
  return calls
end

function M.render_group_preview(group, ctx)
  local tools = group.tools
  if #tools == 0 then return layout.empty() end
  local items, calls = {}, listed_calls(tools)
  if #calls < #tools then
    items[1] = layout.line({ { text = "… " .. (#tools - #calls) .. " hidden", style = { dim = true }, selectable = false } })
  end
  local gutter = "  "
  local width = math.max(0, ctx.width - #gutter)
  local preview_ctx = setmetatable({
    width = width, group = group,
    beside_cols = width >= GROUP_WIDE_COLS and math.min(width // 2, GROUP_BESIDE_MAX_COLS) or nil,
  }, { __index = ctx })
  for _, call in ipairs(calls) do
    items[#items + 1] = header.compose("tool_preview", call, preview_ctx, tool_group_label)
  end
  return layout.gutter(layout.vbox(items), { text = gutter })
end

--- Up to `max` of `names`, then how many more there are.
local function name_list(names, max)
  local shown = {}
  for i = 1, math.min(#names, max) do shown[i] = names[i] end
  if #names > max then shown[#shown + 1] = "+" .. tostring(#names - max) .. " more" end
  return table.concat(shown, ", ")
end

local SUMMARY_LABELS = {
  process = "background processes finished",
  monitor = "monitor events",
  custom = "background events",
  agent = "agent messages",
}

--- One-line summary of several deliveries of `run`: their count, then the
--- processes that failed or where the others came from. Returns the text and
--- its highlight group, `ErrorMsg` when one of them failed.
---@param run "process"|"monitor"|"agent"|"custom"
---@param items table[] Delivery blocks or grouped children.
---@param count? integer Defaults to the number of `items`.
---@return string text
---@return string hl
function M.delivery_summary(run, items, count)
  local failed, sources, seen = {}, {}, {}
  for _, item in ipairs(items) do
    if item.failed then failed[#failed + 1] = item end
    local source = item.source
    if source and source ~= "" and not seen[source] then
      seen[source] = true
      sources[#sources + 1] = source
    end
  end
  local text = (SUMMARY_LABELS[run] or SUMMARY_LABELS.process) .. ": " .. tostring(count or #items)
  if run == "process" then
    if #failed == 1 then
      text = text .. ", 1 failed: " .. failed[1].source .. failed[1].source_after
    elseif #failed > 1 then
      local ids = {}
      for i, item in ipairs(failed) do ids[i] = item.source end
      text = text .. ", " .. tostring(#failed) .. " failed: " .. name_list(ids, 2)
    end
  elseif #sources > 0 then
    text = text .. " from " .. name_list(sources, 3)
  end
  return text, defaults.delivery_hl(run, #failed > 0)
end

-- Each group of deliveries, its run, and what it selects. A notice without
-- its structure does not join the processes it may name.
local DELIVERY_GROUPS = {
  { name = "processes", run = "process", fields = { event = "process_ended" } },
  { name = "monitors", run = "monitor", fields = { run = "monitor" } },
  { name = "events", run = "custom", fields = { run = "custom" } },
  { name = "agents", run = "agent", fields = { run = "agent" } },
}
local DELIVERY_GROUP_RUNS = {}
for _, entry in ipairs(DELIVERY_GROUPS) do DELIVERY_GROUP_RUNS[entry.name] = entry.run end

function M.render_group_header(group, ctx)
  local run = DELIVERY_GROUP_RUNS[group.group_kind or group.name]
  if not run then return tool_group_header(group, ctx) end
  local text, hl = M.delivery_summary(run, defaults.group_children(group), group.child_count)
  return layout.runs({ { { text = text, style = { fg = hl, italic = true } } } })
end

function M.register()
  for _, entry in ipairs(DELIVERY_GROUPS) do
    smelt.transcript.groups.register({
      name = entry.name,
      priority = BUILTIN_GROUP_PRIORITY,
      min = 2,
      default_view = "collapsed",
      selector = { kind = "delivery", fields = entry.fields },
    })
  end

  smelt.transcript.groups.register({
    name = "explore",
    priority = BUILTIN_GROUP_PRIORITY,
    min = 2,
    default_view = "collapsed",
    selector = {
      kind = "tool",
      names = {
        "read_file",
        "grep",
        "glob",
        "outline",
        "find_symbol",
      },
    },
  })

  smelt.transcript.groups.register({
    name = "edit",
    priority = BUILTIN_GROUP_PRIORITY,
    min = 2,
    default_view = false,
    selector = { kind = "tool", names = { "edit_file", "write_file", "edit_notebook" } },
  })

  smelt.transcript.groups.register({
    name = "execute",
    priority = BUILTIN_GROUP_PRIORITY,
    min = 2,
    default_view = "collapsed",
    selector = { kind = "tool", names = { "bash", "stop_process" } },
  })

  smelt.transcript.groups.register({
    name = "lsp",
    priority = BUILTIN_GROUP_PRIORITY,
    min = 2,
    default_view = "collapsed",
    selector = {
      kind = "tool",
      names = {
        "inspect_symbol",
        "inspect_symbol_at",
        "find_definition",
        "find_references",
        "diagnostics",
      },
    },
  })

  smelt.transcript.groups.register({
    name = "web",
    priority = BUILTIN_GROUP_PRIORITY,
    min = 2,
    default_view = "collapsed",
    selector = {
      kind = "tool",
      names = {
        "web_search",
        "web_fetch",
      },
    },
  })
end

package.loaded["smelt.transcript.builtins"] = M

return M
