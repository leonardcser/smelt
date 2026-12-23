-- Context inspection is local: it never adds a message or makes a model request.

local glyphs = require("smelt.chrome.glyphs")
local rows = require("smelt.widgets.rows")

local TARGET = smelt.ui.declare("context", { host = "viewer", panels = { "grid" } })
local MUTED = rows.MUTED
local TOP_TOOLS = 5

local function tokens(bytes) return math.ceil(bytes / 4) end
local function fmt(bytes) return smelt.text.format_tokens(tokens(bytes)) end

-- A theme color eased toward the muted text color, so categories read as
-- one calm palette.
local function muted(group, amount)
  local color, neutral = smelt.theme.rgb(group), smelt.theme.rgb("Comment")
  local rgb = {}
  for i = 1, 3 do rgb[i] = color[i] * (1 - amount) + neutral[i] * amount end
  return { fg = rgb }
end

-- Prompt parts in assembly order, then tools, history and free space.
local function groups_of(data, capacity)
  local system = { name = "system", bytes = data.system_bytes, style = muted("SmeltHeading", 0.75) }
  local groups, by_kind = { system }, {}
  local categories = {
    skills = { name = "skills", style = muted("SmeltSuccess", 0.12) },
    instructions = { name = "instructions", style = muted("SmeltReasonMedium", 0.12) },
    plugins = { name = "plugins", style = muted("SmeltReasonHigh", 0.12) },
    mcp = { name = "mcp", style = muted("SmeltReasonLow", 0.12) },
  }
  for _, section in ipairs(data.sections or {}) do
    local category = categories[section.kind]
    if category then
      local group = by_kind[section.kind]
      if not group then
        group = { name = category.name, bytes = 0, style = category.style }
        by_kind[section.kind], groups[#groups + 1] = group, group
      end
      group.bytes = group.bytes + section.bytes
      system.bytes = system.bytes - section.bytes
    end
  end
  groups[#groups + 1] = { name = "tools", bytes = data.tool_bytes, style = muted("SmeltReasonUltra", 0.35) }
  groups[#groups + 1] = { name = "history", bytes = data.history_bytes, style = muted("SmeltLink", 0.12) }
  local total = data.system_bytes + data.tool_bytes + data.history_bytes
  if capacity then
    groups[#groups + 1] = { name = "free", bytes = math.max(0, capacity - total), free = true }
  end
  return groups, total
end

-- Cells per group across `w`: proportional, at least one for any group in use.
local function split(groups, scale, w)
  local cells, used, biggest = {}, 0, 1
  for i, g in ipairs(groups) do
    cells[i] = g.bytes > 0 and math.max(1, math.floor(g.bytes / scale * w + 0.5)) or 0
    used = used + cells[i]
    if cells[i] > cells[biggest] then biggest = i end
  end
  cells[biggest] = math.max(0, cells[biggest] + w - used)
  return cells
end

local function bar_line(groups, cells)
  local line = {}
  for i, g in ipairs(groups) do
    if cells[i] > 0 then
      line[#line + 1] = g.free and { text = string.rep(glyphs.shade, cells[i]), style = { fg = "SmeltSeparator" } }
        or { text = string.rep(glyphs.block, cells[i]), style = g.style }
    end
  end
  return line
end

local function percent(part, whole)
  local pct = math.floor(part / whole * 100 + 0.5)
  if pct == 0 and part > 0 then return "<1%" end
  return pct .. "%"
end

local function context_lines(data, window, width)
  local capacity = window and window * 4 or nil
  local groups, total = groups_of(data, capacity)
  local scale = math.max(total, capacity or 0, 1)
  local bar_w = math.min(width, 64)
  local cells = split(groups, scale, bar_w)
  local lines = { bar_line(groups, cells), bar_line(groups, cells), rows.blank() }

  for _, g in ipairs(groups) do
    if g.bytes > 0 or g.free then
      lines[#lines + 1] = rows.cells(width, {
        { text = g.free and glyphs.shade or glyphs.block, style = g.free and { fg = "SmeltSeparator" } or g.style },
        { text = g.name, w = rows.LABEL, style = MUTED },
        { text = fmt(g.bytes), w = 7, align = "right" },
        { text = percent(g.bytes, scale), w = 4, align = "right", style = MUTED },
      })
    end
  end

  local tools = {}
  for _, t in ipairs(data.tools or {}) do tools[#tools + 1] = t end
  table.sort(tools, function(a, b) return a.bytes > b.bytes end)
  if #tools > 0 then
    lines[#lines + 1] = rows.blank()
    lines[#lines + 1] = rows.section("largest tools", width)
    for i = 1, math.min(TOP_TOOLS, #tools) do
      lines[#lines + 1] = rows.cells(width, {
        { text = tools[i].name, w = math.max(rows.LABEL + 2, math.min(28, width - 9)), style = MUTED },
        { text = fmt(tools[i].bytes), w = 7, align = "right" },
      })
    end
    if #tools > TOP_TOOLS then
      lines[#lines + 1] = rows.note(string.format("%d more", #tools - TOP_TOOLS))
    end
  end
  return lines
end

local function summary(data, window)
  local total = data.system_bytes + data.tool_bytes + data.history_bytes
  local parts = { "~" .. fmt(total) }
  if window then
    parts[1] = parts[1] .. " / " .. smelt.text.format_tokens(window)
    parts[#parts + 1] = string.format("%d%%", math.floor(tokens(total) / window * 100 + 0.5))
  else
    parts[#parts + 1] = "window unknown"
  end
  if data.native then parts[#parts + 1] = "partial" end
  return table.concat(parts, " " .. glyphs.sep .. " ")
end

smelt.cmd.register("context", function()
  local data = smelt.session.context_breakdown()
  local window = smelt.session.status().context.window
  if window and window <= 0 then window = nil end
  smelt.ui.show({
    name = TARGET, data = data,
    kind = "view",
    height = "fit",
    title = "context",
    context = summary(data, window),
    hints = { { "q", "close" }, { "f1", "keys" } },
    panels = { { function()
      return (rows.body(function(width) return context_lines(data, window, width) end))
    end, name = "grid" } },
    scope = "dialog.view",
  })
end, { description = "show context usage as a colored grid" })
