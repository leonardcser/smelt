-- Charts return spans so callers can compose them with ordinary styled text.
local blocks = { "▏", "▎", "▍", "▌", "▋", "▊", "▉" }

---@class smelt.ui.ProgressOpts
---@field width? integer Inner cells, without the edges. Defaults to 20.
---@field boxed? boolean Draw the edges. Defaults to true.
---@field filled_style? smelt.Style|string Style of the filled cells.
---@field empty_style? smelt.Style|string Style of the empty cells. Defaults to dim.

--- Draw a horizontal bar as styled spans. The ratio is clamped to 0..1.
---@type fun(ratio: number, opts?: smelt.ui.ProgressOpts): smelt.Span[]
function smelt.ui.progress(ratio, opts)
  opts = __smelt_internal.options("smelt.ui.ProgressOpts", opts)
  ratio = math.max(0, math.min(1, ratio))
  local width = opts.width or 20
  assert(math.type(width) == "integer" and width >= 0, "expected a non-negative bar width")
  local cells = ratio * width
  local full = math.floor(cells)
  local remainder = cells - full
  local partial = remainder > 0 and blocks[math.max(1, math.floor(remainder * #blocks + 0.5))] or ""
  local empty = width - full - (partial ~= "" and 1 or 0)
  local dim = { fg = "Comment", dim = true }
  local spans = {
    { text = string.rep("█", full) .. partial, style = opts.filled_style },
    { text = string.rep("░", empty), style = opts.empty_style or dim },
  }
  if opts.boxed ~= false then
    table.insert(spans, 1, { text = "|", style = dim })
    spans[#spans + 1] = { text = "|", style = dim }
  end
  return spans
end

--- Aligned progress rows for `buf:set_lines`. Each ratio is a fraction of 1.
--- Width counts bar cells, excluding labels, values and optional notes.
---@type fun(rows: { label: string, ratio: number, value: string, note?: string }[], width?: integer): smelt.Span[][]
function smelt.ui.meters(rows, width)
  local label, value = 0, 0
  for _, item in ipairs(rows) do
    label = math.max(label, smelt.text.width(item.label))
    value = math.max(value, smelt.text.width(item.value))
  end
  local pad = smelt.text.fit
  local lines = {}
  for i, item in ipairs(rows) do
    local line = smelt.ui.progress(item.ratio, { width = width })
    table.insert(line, 1, { text = "  " .. pad(item.label, label) .. "  ", style = { fg = "Comment" } })
    line[#line + 1] = { text = "  " .. pad(item.value, value), style = { fg = "Normal" } }
    if item.note then line[#line + 1] = { text = "  " .. item.note, style = { fg = "Comment" } } end
    lines[i] = line
  end
  return lines
end

local levels = { " ", "▁", "▂", "▃", "▄", "▅", "▆", "▇", "█" }

--- Render non-negative samples as a string, one cell per value, scaled to the peak.
---@type fun(values: number[]): string
function smelt.ui.sparkline(values)
  local peak, out = 0, {}
  for _, v in ipairs(values) do peak = math.max(peak, v) end
  if peak == 0 then return string.rep(" ", #values) end
  for i, v in ipairs(values) do
    out[i] = levels[1 + math.floor(math.max(0, v) / peak * (#levels - 1) + 0.5)]
  end
  return table.concat(out)
end
