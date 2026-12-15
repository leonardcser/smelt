-- Add today's totals and a seven-day breakdown by provider to /usage and /cost.
local ui = smelt.ui
local day = 86400000

local function dashboard()
  local db <close> = smelt.sqlite.smelt()
  local today = smelt.time.now_ms() // day * day
  local rows = db:query([[
    SELECT provider, SUM(calls) AS calls,
           SUM(prompt_tokens + completion_tokens) AS tokens,
           SUM(CASE WHEN timestamp_ms >= ? THEN calls ELSE 0 END) AS today_calls,
           SUM(CASE WHEN timestamp_ms >= ? THEN prompt_tokens + completion_tokens ELSE 0 END) AS today_tokens
    FROM usage WHERE timestamp_ms >= ?
    GROUP BY provider ORDER BY tokens DESC
  ]], { today, today, today - 6 * day })
  local calls, tokens, today_calls, today_tokens = 0, 0, 0, 0
  for _, row in ipairs(rows) do
    calls, tokens = calls + row.calls, tokens + row.tokens
    today_calls, today_tokens = today_calls + row.today_calls, today_tokens + row.today_tokens
  end
  local function summary(label, n, total)
    local value = n .. (n == 1 and ' call    ' or ' calls   ') .. smelt.text.format_tokens(total)
    return { { text = label, style = 'Comment' }, { text = value .. (total == 1 and ' token' or ' tokens') } }
  end
  local lines = {
    summary('Today (UTC)   ', today_calls, today_tokens),
    summary('Last 7 days   ', calls, tokens),
    { { text = 'By provider · share of tokens', style = 'SmeltAccent' } },
  }
  local meters = {}
  for i, row in ipairs(rows) do
    local ratio = tokens > 0 and row.tokens / tokens or 0
    meters[i] = { label = row.provider or 'unknown', ratio = ratio, value = ('%.0f%%'):format(ratio * 100) }
  end
  for _, line in ipairs(ui.meters(meters, 14)) do lines[#lines + 1] = line end
  if #rows == 0 then lines[#lines + 1] = 'No calls this week' end
  return lines
end

ui.source('usage', 'dashboard', function()
  return ui.text({ lines = dashboard, interactive = true, wrap = false })
end, { order = 15 })
