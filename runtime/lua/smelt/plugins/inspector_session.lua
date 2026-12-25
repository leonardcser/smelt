-- The inspector's session tab: model, context, tokens, cost, compaction and location.

local inspector = require("smelt.inspector")
local hud = require("smelt.widgets.hud")
local glyphs = require("smelt.chrome.glyphs")
local spans = require("smelt.widgets.spans")

local SEP = " " .. glyphs.sep .. " "
local MUTED = { fg = "Comment" }

-- `200k` rather than `200.0k`.
local function tokens(n) return (smelt.text.format_tokens(n or 0):gsub("%.0([kmb])$", "%1")) end

local function plural(n, word) return n .. " " .. word .. (n == 1 and "" or "s") end

local function joined(parts)
  local out = {}
  for _, part in ipairs(parts) do
    if part then
      if #out > 0 then out[#out + 1] = { text = SEP, style = MUTED } end
      for _, s in ipairs(spans.of(part)) do out[#out + 1] = s end
    end
  end
  return out
end

local function muted(text) return { { text = text, style = MUTED } } end

local function number(v)
  if v == math.floor(v) then return string.format("%d", v) end
  return string.format("%.3g", v)
end

local function host_of(url)
  if not url or url == "" then return nil end
  return (url:gsub("^%a+://", ""))
end

-- ── Model ────────────────────────────────────────────────────────────

local FEATURES = {
  { "tool_calling", "tools" }, { "supports_reasoning", "reasoning" },
}

local function features(caps)
  local yes, unknown = {}, {}
  for _, f in ipairs(FEATURES) do
    local v = caps[f[1]]
    if v == true then yes[#yes + 1] = f[2] elseif v == nil then unknown[#unknown + 1] = f[2] end
  end
  local parts = {}
  if #yes > 0 then parts[#parts + 1] = table.concat(yes, ", ") end
  if #unknown > 0 then parts[#parts + 1] = muted(table.concat(unknown, ", ") .. " unknown") end
  if #parts == 0 then parts[1] = muted("none") end
  return joined(parts)
end

local function sampling(cfg)
  local parts = {}
  local fields = { { "temperature", "temp" }, { "top_p", "top-p" }, { "top_k", "top-k" }, { "min_p", "min-p" }, { "repeat_penalty", "repeat" } }
  for _, f in ipairs(fields) do
    if cfg[f[1]] ~= nil then parts[#parts + 1] = f[2] .. " " .. number(cfg[f[1]]) end
  end
  if #parts == 0 then return muted("provider defaults") end
  return joined(parts)
end

local function model_block(status, caps, cfg)
  local sources = caps.sources or {}
  local name = { { text = caps.model or status.model or "none" } }
  if status.resolved and status.resolved ~= "" then
    name[#name + 1] = { text = " runs " .. status.resolved, style = MUTED }
  end
  local mode = { status.mode and status.mode.name or "normal" }
  local effort = status.reasoning and status.reasoning.effort
  if caps.supports_reasoning ~= false and effort then mode[#mode + 1] = "reasoning " .. effort end
  local fast = smelt.model.fast()
  if fast.supported then mode[#mode + 1] = fast.active and "fast" or muted("fast off") end
  local input = { { text = table.concat(caps.input_modalities or { "text" }, ", ") } }
  if sources.input_modalities == "default" then input[#input + 1] = { text = SEP .. "assumed", style = MUTED } end
  local rows = {
    { "name", name },
    { "provider", joined({ caps.provider or status.provider or "none", caps.provider_type and muted(caps.provider_type) }) },
    { "endpoint", host_of(caps.api_base or status.api_base) or muted("none"), prio = 2 },
    { "mode", joined(mode) },
    { "input", input, prio = 2 },
    { "features", features(caps), prio = 3 },
    { "max output", caps.max_tokens and (tokens(caps.max_tokens) .. " tokens") or muted("unknown"), prio = 3 },
    { "sampling", sampling(cfg), prio = 3 },
  }
  local b = cfg.thinking_budgets
  if b then
    rows[#rows + 1] = { "thinking", joined({ "low " .. tokens(b.low), "high " .. tokens(b.high), "max " .. tokens(b.max) }), prio = 3 }
  end
  return { title = "model", rows = rows }
end

-- ── Context ──────────────────────────────────────────────────────────

local function threshold() return smelt.settings.compact_threshold or 0.8 end

-- `used of window`, then a gauge when there is room, then the percentage.
local function usage(context, width)
  local used, window = context.tokens, context.window
  if not used then
    if context.previous_tokens then
      return joined({ tokens(context.previous_tokens), muted("recalculating") })
    end
    return muted("no reading yet")
  end
  if not window or window <= 0 then return { { text = tokens(used) } } end
  local ratio = used / window
  local pct = string.format("%d%%", math.floor(ratio * 100 + 0.5))
  local level = ratio >= threshold() and "ErrorMsg" or (ratio >= threshold() - 0.1 and "WarningMsg" or nil)
  local out = { { text = tokens(used) }, { text = " of ", style = MUTED }, { text = tokens(window) } }
  local room = width - spans.width(out) - #pct - 2
  local bar = math.min(12, room - 1)
  if bar >= 6 then
    local fill = math.max(ratio > 0 and 1 or 0, math.floor(ratio * bar + 0.5))
    out[#out + 1] = { text = "  " }
    out[#out + 1] = { text = string.rep(glyphs.block, fill), style = level and { fg = level } or nil }
    out[#out + 1] = { text = string.rep(glyphs.shade, bar - fill), style = MUTED }
    out[#out + 1] = { text = " " .. pct, style = level and { fg = level } or MUTED }
  else
    out[#out + 1] = { text = "  " .. pct, style = level and { fg = level } or MUTED }
  end
  return out
end

local function compaction(status, info)
  local compact = smelt.state.get("compact")
  local parts = {}
  -- Other agents decide on their own when to compact.
  if status.provider ~= "claude-code" and status.provider ~= "acp" then
    local automatic = smelt.settings.auto_compact or smelt.settings.unattended
    parts[1] = automatic and string.format("auto at %d%%", math.floor(threshold() * 100 + 0.5)) or "manual"
  end
  local total = info.compaction_count or 0
  parts[#parts + 1] = total > 0 and plural(total, "run") or muted("none yet")
  local failures = compact.failures or 0
  if failures > 0 then parts[#parts + 1] = { { text = failures .. " failed", style = { fg = "WarningMsg" } } } end
  return joined(parts)
end

local function context_block(status, info)
  local t = info.tokens or {}
  local context = status.context or {}
  local pricing = smelt.model.pricing() or {}
  local traffic = {}
  if (t.input or 0) > 0 then traffic[#traffic + 1] = tokens(t.input) .. " in" end
  if (t.output or 0) > 0 then traffic[#traffic + 1] = tokens(t.output) .. " out" end
  if (t.reasoning or 0) > 0 then traffic[#traffic + 1] = tokens(t.reasoning) .. " reasoning" end
  if #traffic == 0 then traffic[1] = muted("none yet") end
  local cache
  if (t.cache_read or 0) > 0 or (t.cache_write or 0) > 0 then
    cache = joined({
      (t.cache_read or 0) > 0 and (tokens(t.cache_read) .. " read") or nil,
      (t.cache_write or 0) > 0 and (tokens(t.cache_write) .. " written") or nil,
      t.cache_hit_ratio and string.format("%d%% hit", math.floor(t.cache_hit_ratio * 100 + 0.5)) or nil,
    })
  else
    cache = muted("no reads")
  end
  local cost = status.cost or 0
  local cost_value
  if pricing.source == "none" or pricing.source == nil then
    cost_value = cost > 0 and smelt.text.format_cost(cost) or muted("not priced")
  else
    cost_value = joined({ smelt.text.format_cost(cost), pricing.source == "config override" and muted("custom prices") or nil })
  end
  return { title = "context", rows = {
    { "used", spans = function(w, label_w) return hud.kv("used", usage(context, w - label_w), label_w, w) end },
    { "tokens", joined(traffic) },
    { "cache", cache, prio = 2 },
    { "cost", cost_value, prio = 2 },
    { "compaction", compaction(status, info), prio = 2 },
  } }
end

-- ── Session ──────────────────────────────────────────────────────────

local function path_row(label, path)
  return { label, spans = function(w, label_w)
    local cut = spans.cells(w - label_w, { { text = path, flex = true, cut = "left" } })
    return hud.kv(label, cut, label_w, w)
  end }
end

local function home_path(path)
  local home = smelt.os.getenv("HOME")
  if home and home ~= "" and path:sub(1, #home + 1) == home .. "/" then return "~" .. path:sub(#home + 1) end
  return path
end

local function session_block(info)
  local wt = info.worktree or {}
  local activity = { smelt.signal.get("work_state") or "idle" }
  activity[#activity + 1] = plural(info.message_count or info.history_count or 0, "message")
  local rows = {
    { "id", info.id and info.id:sub(1, 8) or muted("new"), prio = 2 },
    path_row("directory", home_path(smelt.os.cwd())),
  }
  if wt.managed then rows[#rows + 1] = { "worktree", wt.name ~= "" and wt.name or wt.path } end
  if wt.branch and wt.branch ~= "" then rows[#rows + 1] = { "branch", wt.branch, prio = 2 } end
  rows[#rows + 1] = { "activity", joined(activity) }
  return { title = "session", rows = rows }
end

local function lines(width, max_rows)
  local status = smelt.session.status()
  local info = smelt.session.info()
  local caps = smelt.model.capabilities() or {}
  local cfg = smelt.model.config() or {}
  return hud.layout({
    model_block(status, caps, cfg),
    context_block(status, info),
    session_block(info),
  }, width, max_rows)
end

inspector.tab({ id = "session", label = "session", lines = lines })
