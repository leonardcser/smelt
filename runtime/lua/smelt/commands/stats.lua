-- Built-in /stats command.

local TARGET = smelt.ui.declare("stats", { host = "viewer", panels = { "overview" } })
local DIM = { fg = "Comment" }
local HEAD = { fg = "SmeltAccent", bold = true }
local VALUE = { fg = "Normal" }
local ACCENT = { fg = "SmeltAccent" }
local HEAT_EMPTY = { fg = "Comment", dim = true }

local function span(text, style) return { text = text, style = style } end
local function row(...) return { ... } end
local function append(dst, src) for _, line in ipairs(src) do dst[#dst + 1] = line end end

local function mix(a, b, t)
  return { a[1] + (b[1] - a[1]) * t, a[2] + (b[2] - a[2]) * t, a[3] + (b[3] - a[3]) * t }
end

local function heat_styles()
  local accent = smelt.theme.rgb("SmeltAccent")
  local white = { 255, 255, 255 }
  return {
    { fg = mix(accent, white, 0.55) },
    { fg = mix(accent, white, 0.25) },
    { fg = accent },
  }
end

local fmt, cost = smelt.text.format_tokens, smelt.text.format_cost
local HOUR, DAY = 3600000, 86400000

local function activity(db, size, last, count)
  local values = {}
  for i = 1, count do values[i] = 0 end
  local first = last - count + 1
  for _, item in ipairs(db:query([[
    SELECT timestamp_ms / ? AS bucket, SUM(prompt_tokens + completion_tokens) AS tokens
    FROM usage WHERE timestamp_ms >= ? AND timestamp_ms < ? GROUP BY bucket
  ]], { size, first * size, (last + 1) * size })) do
    values[item.bucket - first + 1] = item.tokens
  end
  return values
end

local function load_stats()
  local db <close> = smelt.sqlite.smelt()
  local models = db:query([[
    SELECT model, SUM(calls) AS calls, SUM(prompt_tokens) AS prompt,
           SUM(completion_tokens) AS completion, COALESCE(SUM(cost_usd), 0) AS cost,
           COALESCE(SUM(cache_read_tokens), 0) AS cache_read,
           COALESCE(SUM(cache_write_tokens), 0) AS cache_write,
           COALESCE(SUM(reasoning_tokens), 0) AS reasoning
    FROM usage GROUP BY model ORDER BY prompt + completion DESC, model
  ]])
  if #models == 0 then return end
  local stats = { by_model = models }
  for _, m in ipairs(models) do
    for _, key in ipairs({ 'calls', 'prompt', 'completion', 'cache_read', 'cache_write', 'reasoning', 'cost' }) do
      stats[key] = (stats[key] or 0) + m[key]
    end
    m.total = m.prompt + m.completion
  end
  local now = smelt.time.now_ms()
  stats.hours = activity(db, HOUR, now // HOUR, 24)
  -- UTC day zero was a Thursday. End the grid on this week's Sunday.
  local today = now // DAY
  stats.days = activity(db, DAY, today + (3 - today) % 7, 84)
  return stats
end

local function kv_lines(items)
  local width = 0
  for _, item in ipairs(items) do width = math.max(width, #item[1]) end
  local lines = {}
  for _, item in ipairs(items) do
    lines[#lines + 1] = row(span(string.format("%-" .. width .. "s  ", item[1]), DIM), span(item[2], VALUE))
  end
  return lines
end

local function summary_lines(stats)
  local total = stats.prompt + stats.completion
  local cached = stats.cache_read + stats.cache_write
  local items = {}
  if stats.cost > 0 then items[#items + 1] = { "total cost", cost(stats.cost) } end
  items[#items + 1] = { "calls", tostring(stats.calls) }
  items[#items + 1] = { "tokens", string.format("%s standard (%s input + %s output)", fmt(total), fmt(stats.prompt), fmt(stats.completion)) }
  if cached > 0 then
    items[#items + 1] = { "cached", string.format("%s (%s read + %s write)", fmt(cached), fmt(stats.cache_read), fmt(stats.cache_write)) }
  end
  if stats.reasoning > 0 then items[#items + 1] = { "reasoning", fmt(stats.reasoning) .. " output detail" } end
  if stats.calls > 0 then items[#items + 1] = { "avg/call", fmt(total // stats.calls) .. " standard tokens" } end
  return kv_lines(items)
end

local function model_lines(stats)
  local models = stats.by_model
  if #models <= 1 then return {} end
  local show_cost = stats.cost > 0
  local show_cache = stats.cache_read + stats.cache_write > 0
  local show_reasoning = stats.reasoning > 0

  local model_width, calls_width, tokens_width, cost_width = 0, 0, 0, 0
  for _, m in ipairs(models) do
    model_width = math.max(model_width, smelt.text.width(m.model))
    calls_width = math.max(calls_width, #tostring(m.calls))
    tokens_width = math.max(tokens_width, #fmt(m.total))
    cost_width = math.max(cost_width, #cost(m.cost))
  end

  local lines = { row(span("", DIM)), row(span("per model", HEAD)) }
  for _, m in ipairs(models) do
    local value = string.format(
      "%" .. calls_width .. "d %-5s  %" .. tokens_width .. "s standard",
      m.calls,
      m.calls == 1 and "call" or "calls",
      fmt(m.total)
    )
    if show_cache then value = value .. "  cached=" .. fmt(m.cache_read + m.cache_write) end
    if show_reasoning then value = value .. "  reasoning=" .. fmt(m.reasoning) end
    if show_cost then value = value .. "  " .. string.format("%" .. cost_width .. "s", cost(m.cost)) end
    lines[#lines + 1] = row(span("  " .. smelt.text.fit(m.model, model_width) .. "  ", DIM), span(value, VALUE))
  end
  return lines
end

local function hourly_lines(stats)
  return {
    row(span("last 24 hours", HEAD)),
    row(span(smelt.ui.sparkline(stats.hours), ACCENT)),
    row(span("24h ago ─────────────── now", DIM)),
  }
end

local function daily_lines(stats)
  local values = stats.days
  local max = math.max(1, table.unpack(values))

  local styles = heat_styles()
  local labels = { "Mo", "Tu", "We", "Th", "Fr", "Sa", "Su" }
  local lines = { row(span("", DIM)), row(span("daily activity (12 weeks)", HEAD)) }
  for row_idx, label in ipairs(labels) do
    local out = row(span(label .. "  ", DIM))
    for week = 0, 11 do
      local v = values[week * 7 + row_idx] or 0
      if v == 0 then
        out[#out + 1] = span("■", HEAT_EMPTY)
      else
        local level = math.max(1, math.min(#styles, math.floor((v / max) * (#styles - 1) + 1)))
        out[#out + 1] = span("■", styles[level])
      end
      if week < 11 then out[#out + 1] = span(" ", DIM) end
    end
    lines[#lines + 1] = out
  end
  return lines
end

local function line_width(line)
  local width = 0
  for _, part in ipairs(line) do width = width + smelt.text.width(part.text) end
  return width
end

local function merge_rows(left, right, gap)
  gap = gap or 6
  local left_width = 0
  for _, line in ipairs(left) do left_width = math.max(left_width, line_width(line)) end
  local rows = math.max(#left, #right)
  local lines = {}
  for i = 1, rows do
    local out = {}
    local l = left[i] or row(span("", DIM))
    for _, part in ipairs(l) do out[#out + 1] = part end
    out[#out + 1] = span(string.rep(" ", left_width - line_width(l) + gap), DIM)
    local r = right[i] or row(span("", DIM))
    for _, part in ipairs(r) do out[#out + 1] = part end
    lines[#lines + 1] = out
  end
  return lines
end

local function stats_lines()
  local stats = load_stats()
  if not stats then return { row(span("No metrics recorded yet.", HEAD)) } end
  local left = {}
  append(left, summary_lines(stats))
  append(left, model_lines(stats))
  local right = {}
  append(right, hourly_lines(stats))
  append(right, daily_lines(stats))
  return merge_rows(left, right)
end

smelt.cmd.register("stats", function()
  smelt.ui.show({
    name = TARGET,
    title = "stats",
    max_height = "50%",
    panels = { { function()
      return smelt.ui.text({ lines = stats_lines, interactive = true, wrap = false })
    end, name = "overview" } },
    scope = "dialog.viewer",
  })
end, { desc = "show token usage statistics" })
