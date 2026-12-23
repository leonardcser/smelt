-- Built-in /stats command: token usage across all sessions.

local glyphs = require("smelt.chrome.glyphs")
local row_kit = require("smelt.widgets.rows")
local spans = require("smelt.widgets.spans")

local TARGET = smelt.ui.declare("stats", { host = "viewer", panels = { "overview" } })
local MUTED = row_kit.MUTED
local fmt, cost = smelt.text.format_tokens, smelt.text.format_cost
local HOUR, DAY = 3600000, 86400000
local WEEKS = 12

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
    for _, key in ipairs({ "calls", "prompt", "completion", "cache_read", "cache_write", "reasoning", "cost" }) do
      stats[key] = (stats[key] or 0) + m[key]
    end
    m.total = m.prompt + m.completion
  end
  local now = smelt.time.now_ms()
  stats.hours = activity(db, HOUR, now // HOUR, 24)
  -- UTC day zero was a Thursday. End the grid on this week's Sunday.
  local today = now // DAY
  stats.days = activity(db, DAY, today + (3 - today) % 7, WEEKS * 7)
  return stats
end

-- ── Sections ──────────────────────────────────────────────────────────

local function total_lines(stats, width)
  local rows = {}
  if stats.cost > 0 then rows[#rows + 1] = { "cost", cost(stats.cost) } end
  rows[#rows + 1] = { "calls", tostring(stats.calls) }
  rows[#rows + 1] = { "input", fmt(stats.prompt) }
  rows[#rows + 1] = { "output", fmt(stats.completion) }
  if stats.cache_read + stats.cache_write > 0 then rows[#rows + 1] = { "cached", fmt(stats.cache_read + stats.cache_write) } end
  if stats.reasoning > 0 then rows[#rows + 1] = { "reasoning", fmt(stats.reasoning) } end
  if stats.calls > 0 then rows[#rows + 1] = { "per call", fmt((stats.prompt + stats.completion) // stats.calls) } end
  local lines = { row_kit.section("totals", width) }
  for _, r in ipairs(rows) do
    lines[#lines + 1] = row_kit.cells(width, { { text = r[1], w = row_kit.LABEL, style = MUTED }, { text = r[2], w = 8, align = "right" } })
  end
  return lines
end

local function model_lines(stats, width)
  local show_cost = stats.cost > 0
  local function row(model, calls, tokens, price, s)
    return row_kit.cells(width, {
      { text = model, flex = true, style = s },
      { text = calls, w = 5, align = "right", style = s },
      { text = tokens, w = 7, align = "right", style = s },
      show_cost and { text = price, w = 7, align = "right", style = s, min = 36 } or nil,
    })
  end
  local lines = { row_kit.section("models", width), row("", "calls", "tokens", "cost", MUTED) }
  for _, m in ipairs(stats.by_model) do
    lines[#lines + 1] = row(m.model, tostring(m.calls), fmt(m.total), m.cost > 0 and cost(m.cost) or "-")
  end
  return lines
end

-- Columns of `cell` blocks, `rows` tall, scaled to the peak; zero values
-- leave a shaded baseline.
local function bar_chart(values, rows, cell, gap)
  local peak = math.max(1, table.unpack(values))
  local lines = {}
  for r = rows, 1, -1 do
    local line = {}
    for i, v in ipairs(values) do
      local h = v > 0 and math.max(1, math.floor(v / peak * rows + 0.5)) or 0
      if h >= r then
        line[#line + 1] = { text = string.rep(glyphs.block, cell) }
      elseif r == 1 then
        line[#line + 1] = { text = string.rep(glyphs.shade, cell), style = { fg = "SmeltSeparator" } }
      else
        line[#line + 1] = { text = string.rep(" ", cell) }
      end
      if gap > 0 and i < #values then line[#line + 1] = { text = string.rep(" ", gap) } end
    end
    lines[#lines + 1] = line
  end
  return lines, #values * cell + (#values - 1) * gap
end

local function axis(left, right, span)
  return { { text = left .. string.rep(" ", math.max(1, span - smelt.text.width(left) - smelt.text.width(right))) .. right, style = MUTED } }
end

local function hourly_lines(stats, width)
  local hours, cell = stats.hours, 1
  if width < 47 then
    -- Two-hour bars keep the gaps when 24 hourly bars do not fit.
    hours, cell = {}, 2
    for i = 1, #stats.hours, 2 do hours[#hours + 1] = stats.hours[i] + (stats.hours[i + 1] or 0) end
  end
  local chart, span = bar_chart(hours, 4, cell, 1)
  local lines = { row_kit.section("last 24 hours", math.min(width, math.max(span, 30))) }
  row_kit.add(lines, chart)
  lines[#lines + 1] = axis("24h ago", "now", span)
  return lines
end

local function weekly_lines(stats, width)
  local weeks = {}
  for week = 1, WEEKS do
    local sum = 0
    for day = 1, 7 do sum = sum + (stats.days[(week - 1) * 7 + day] or 0) end
    weeks[week] = sum
  end
  local roomy = width >= 47
  local chart, span = bar_chart(weeks, 4, roomy and 3 or 2, 1)
  local lines = { row_kit.section("last " .. WEEKS .. " weeks", math.min(width, math.max(span, 30))) }
  row_kit.add(lines, chart)
  lines[#lines + 1] = axis(WEEKS .. "w ago", "this week", span)
  return lines
end

-- Two columns side by side, the left padded to `left_w`.
local function columns(left, right, left_w, gap)
  local out = {}
  for i = 1, math.max(#left, #right) do
    local line = {}
    local l = left[i] or {}
    for _, s in ipairs(l) do line[#line + 1] = s end
    line[#line + 1] = { text = string.rep(" ", left_w - spans.width(l) + gap) }
    for _, s in ipairs(right[i] or {}) do line[#line + 1] = s end
    out[i] = line
  end
  return out
end

local function stats_lines(stats, width)
  if not stats then return row_kit.empty("no usage recorded yet") end
  local function stack(parts)
    local out = {}
    for i, part in ipairs(parts) do
      if i > 1 then out[#out + 1] = row_kit.blank() end
      row_kit.add(out, part)
    end
    return out
  end
  local right_w = 47
  if width >= 44 + 4 + right_w then
    local left_w = width - right_w - 4
    local left = stack({ total_lines(stats, left_w), model_lines(stats, left_w) })
    local right = stack({ hourly_lines(stats, right_w), weekly_lines(stats, right_w) })
    return columns(left, right, left_w, 4)
  end
  return stack({ total_lines(stats, width), model_lines(stats, width), hourly_lines(stats, width), weekly_lines(stats, width) })
end

smelt.cmd.register("stats", function()
  local stats
  local function overview()
    local loading = true
    local win, refresh = row_kit.body(function(width)
      if loading then return { row_kit.note("loading" .. glyphs.ell) } end
      return stats_lines(stats, width)
    end)
    smelt.spawn(function()
      stats = load_stats()
      loading = false
      refresh()
    end)
    return win
  end
  smelt.ui.show({
    name = TARGET, kind = "view", placement = "page", title = "stats",
    context = function() return stats and (#stats.by_model .. " models " .. glyphs.sep .. " all sessions") end,
    hints = { { action = "close" }, { "f1", "keys" } },
    panels = { { overview, name = "overview" } },
    scope = "dialog.view",
  })
end, { description = "show token usage statistics" })
