-- `/usage` and `/cost` - session cost plus the active provider's plan limits.
--
-- Provider usage is cached and prefetched in the background on startup.
-- Opening the view renders whatever is cached at once; limits are dimmed
-- while a refresh is in flight and bright once fresh. Closing the view
-- unsubscribes from further updates.

local glyphs = require("smelt.chrome.glyphs")
local row_kit = require("smelt.widgets.rows")
local cache = require("smelt.commands.usage.cache")
local usage_provider = require("smelt.usage_provider").detect
local modal = require("smelt.modal")
local sheet = require("smelt.widgets.choices")

local declare = smelt.ui.declare
local TARGET = declare("usage", { host = "viewer", panels = { "pricing", "provider" } })
local RESET, RESET_PICK = declare("usage.reset"), declare("usage.reset.pick")

smelt.keymap.scope("usage", {
  desc = "Usage",
  extends = "dialog.view",
  actions = {
    refresh = "Refresh provider usage",
    redeem  = "Use a usage limit reset",
  },
  keys = {
    { "n", "r",     "refresh" },
    { "",  "<C-r>", "refresh" },
    { "n", "u",     "redeem"  },
  },
})

local MUTED = row_kit.MUTED
local fmt_tokens, fmt_cost = smelt.text.format_tokens, smelt.text.format_cost

local function sep() return " " .. glyphs.sep .. " " end

-- ── Reset credits ─────────────────────────────────────────────────────

local function reset_options(credits)
  local options = credits and credits.options
  return type(options) == "table" and options or {}
end

-- The resets `credits` lets the user choose from: each reported option, or
-- one reset of any credit. `id` names the credit to spend, nil for any.
local function reset_choices(credits)
  if not credits then return {} end
  local choices = {}
  for _, option in ipairs(reset_options(credits)) do
    choices[#choices + 1] = {
      id = option.id, label = option.label, description = option.description,
      count = option.count or 0, expires_at_ms = option.expires_at_ms, refills = option.refills,
    }
  end
  if #choices == 0 and (credits.count or 0) > 0 then
    choices[1] = { label = "usage reset", count = credits.count or 0 }
  end
  return choices
end

-- Expiry groups of a Codex inventory, soonest first: `{ count, expires_at_ms? }`.
local function expiry_groups(credits)
  local inventory = credits and credits.inventory
  if type(inventory) ~= "table" or #inventory ~= credits.count then return {} end
  local groups, by_day = {}, {}
  for _, credit in ipairs(inventory) do
    local day = credit.expires_at_ms and smelt.time.format("%Y-%m-%d", { at = credit.expires_at_ms }) or "never"
    local group = by_day[day]
    if not group then
      group = { count = 0, expires_at_ms = credit.expires_at_ms }
      by_day[day], groups[#groups + 1] = group, group
    end
    group.count = group.count + 1
    if credit.expires_at_ms and credit.expires_at_ms < (group.expires_at_ms or math.huge) then
      group.expires_at_ms = credit.expires_at_ms
    end
  end
  table.sort(groups, function(a, b) return (a.expires_at_ms or math.huge) < (b.expires_at_ms or math.huge) end)
  return groups
end

local function expiry_text(at_ms, count)
  if not at_ms then return count == 1 and "does not expire" or "do not expire" end
  return (count == 1 and "expires " or "expire ") .. smelt.time.format("%b %d", { at = at_ms })
end

-- ── Rows ──────────────────────────────────────────────────────────────

local function short_label(label)
  return (tostring(label or ""):gsub("%s+limit$", ""))
end

local function dimmed(lines)
  for _, line in ipairs(lines) do
    for _, s in ipairs(line) do
      local st = {}
      if type(s.style) == "table" then for k, v in pairs(s.style) do st[k] = v end
      elseif type(s.style) == "string" then st.fg = s.style end
      st.dim = true
      s.style = st
    end
  end
  return lines
end

-- Cost and token totals, right-aligned, with the price per million tokens.
local function session_rows(width)
  local status = smelt.session.status() or {}
  local tokens = (smelt.session.info() or {}).tokens or {}
  local pricing = smelt.model.pricing() or {}
  local priced = pricing.source and pricing.source ~= "none"
  local function rate(value)
    value = tonumber(value) or 0
    if not priced or value == 0 then return "" end
    return fmt_cost(value) .. " / 1M"
  end
  local rows = {
    { "cost", fmt_cost(tonumber(status.cost) or 0), "" },
    { "input", fmt_tokens(tonumber(tokens.input) or 0), rate(pricing.input) },
    { "output", fmt_tokens(tonumber(tokens.output) or 0), rate(pricing.output) },
  }
  if (tonumber(tokens.cache_read) or 0) > 0 then
    rows[#rows + 1] = { "cache read", fmt_tokens(tokens.cache_read), rate(pricing.cache_read) }
  end
  if (tonumber(tokens.cache_write) or 0) > 0 then
    rows[#rows + 1] = { "cache write", fmt_tokens(tokens.cache_write), rate(pricing.cache_write) }
  end
  local lines = {}
  for _, r in ipairs(rows) do
    lines[#lines + 1] = row_kit.cells(width, {
      { text = r[1], w = row_kit.LABEL, style = MUTED },
      { text = r[2], w = 8, align = "right" },
      { text = r[3], w = 14, align = "right", style = MUTED, min = 40 },
    })
  end
  return lines
end

-- One meter per limit: label, bar, percent used, and the reset time, which
-- keeps its full width while the bar gives way.
-- The window a limit spans, from labels like "5h limit" or "review 7d limit".
local function window_ms(label)
  local n, unit = tostring(label or ""):match("(%d+)%s*([hd])")
  if not n then return nil end
  return tonumber(n) * (unit == "h" and 3600000 or 86400000)
end

-- How much of its window has passed, 0..1, or nil when unknown.
local function elapsed(item)
  local span, reset = window_ms(item.label), tonumber(item.reset_at_ms)
  if not span or not reset then return nil end
  return math.max(0, math.min(1, 1 - (reset - smelt.time.now_ms()) / span))
end

-- Meters stay gray while usage keeps pace with the window; they turn yellow
-- ahead of pace and red when the limit runs out before it resets.
local function pace_color(ratio, done)
  if ratio >= 0.95 then return "ErrorMsg" end
  if not done then return ratio >= 0.8 and "WarningMsg" or nil end
  if ratio < 0.25 then return nil end
  local rate = ratio / math.max(done, 0.05)
  if rate >= 1.5 then return "ErrorMsg" end
  if rate >= 1.1 then return "WarningMsg" end
end

local function limit_rows(report, width)
  local rows = {}
  if type(report.summary) == "table" then rows[#rows + 1] = report.summary end
  for _, item in ipairs(report.limits or {}) do
    if type(item) == "table" then rows[#rows + 1] = item end
  end
  local label_w = 4
  for _, item in ipairs(rows) do label_w = math.max(label_w, smelt.text.width(short_label(item.label))) end
  if report.credits then label_w = math.max(label_w, smelt.text.width("credits")) end
  label_w = math.min(label_w, row_kit.LABEL)
  local prefix = width >= 64 and "resets " or ""
  local reset_w = 0
  for _, item in ipairs(rows) do
    local when = row_kit.when(item.reset_at_ms)
    if when then reset_w = math.max(reset_w, smelt.text.width(prefix .. when)) end
  end
  local tail = 2 + 4 + (reset_w > 0 and reset_w + 2 or 0)
  local bar_w = math.max(4, math.min(32, width - label_w - 2 - tail))

  local lines = {}
  for _, item in ipairs(rows) do
    local used, limit = tonumber(item.used) or 0, tonumber(item.limit) or 0
    local ratio = limit > 0 and used / limit or 0
    local value = limit > 0 and string.format("%d%%", math.floor(ratio * 100 + 0.5)) or fmt_tokens(used)
    local done = elapsed(item)
    local color = limit > 0 and pace_color(ratio, done) or nil
    local line = { { text = row_kit.fit(short_label(item.label), label_w) .. "  ", style = MUTED } }
    row_kit.add(line, row_kit.meter(ratio, bar_w, { fill = color and { fg = color } or MUTED, tick = done }))
    line[#line + 1] = { text = "  " .. row_kit.fit(value, 4, { align = "right" }), style = color and { fg = color } or nil }
    local when = row_kit.when(item.reset_at_ms)
    if when then line[#line + 1] = { text = "  " .. prefix .. when, style = MUTED } end
    lines[#lines + 1] = line
  end
  if report.credits then
    lines[#lines + 1] = { { text = row_kit.fit("credits", label_w) .. "  ", style = MUTED }, { text = tostring(report.credits) } }
  end
  return lines, label_w
end

local function reset_rows(credits, width, label_w)
  local lines = {}
  local choices = reset_choices(credits)
  local lw = label_w
  for _, choice in ipairs(choices) do lw = math.max(lw, smelt.text.width(choice.label)) end
  for _, choice in ipairs(choices) do
    local groups = choice.id == nil and expiry_groups(credits) or {}
    local expiry
    if choice.expires_at_ms then expiry = expiry_text(choice.expires_at_ms, 1)
    elseif #groups == 1 then expiry = expiry_text(groups[1].expires_at_ms, groups[1].count) end
    lines[#lines + 1] = row_kit.cells(width, {
      { text = choice.label, w = lw, style = MUTED },
      { text = tostring(choice.count) .. " left", w = 7, align = "right" },
      { text = expiry or "", flex = true, style = MUTED },
    })
    if #groups > 1 then
      for _, group in ipairs(groups) do
        lines[#lines + 1] = row_kit.cells(width, {
          { text = "", w = lw },
          { text = tostring(group.count), w = 7, align = "right" },
          { text = expiry_text(group.expires_at_ms, group.count), flex = true, style = MUTED },
        })
      end
    end
    if choice.refills then
      lines[#lines + 1] = row_kit.cells(width, {
        { text = "", w = lw },
        { text = "refills " .. choice.refills, flex = true, style = MUTED },
      })
    end
  end
  return lines
end

-- ── View ──────────────────────────────────────────────────────────────

local function usage_key(provider, api_base)
  return cache.key(provider, (api_base or "") .. "\0" .. (smelt.auth.usage_scope(provider) or ""))
end

local function fetch_usage(provider, api_base, key)
  if usage_key(provider, api_base) ~= key then return nil, "sign-in changed - refreshing usage" end
  local report, err = smelt.auth.managed_usage(provider)
  if usage_key(provider, api_base) ~= key then return nil, "sign-in changed - refreshing usage" end
  return report, err
end

-- The configured provider name, for providers without plan limits.
local function provider_name(fallback)
  local caps = smelt.model.capabilities and smelt.model.capabilities() or {}
  return caps.provider or fallback
end

local function provider_panel(view)
  local provider, title, api_base = usage_provider()
  local key = provider and usage_key(provider, api_base)
  local entry = key and cache.get(key)
  local closed = false
  local shown_credits = entry and entry.report and entry.report.reset_credits
  local refresh_view

  local function fetch(fetch_key) return fetch_usage(provider, api_base, fetch_key) end

  local function callback(next_entry)
    if closed then return end
    entry = next_entry
    if entry and entry.report then shown_credits = entry.report.reset_credits end
    refresh_view()
  end

  local function sync_scope()
    if not provider or closed then return end
    local current = usage_key(provider, api_base)
    if current == key then return end
    cache.unsubscribe(key, callback)
    shown_credits = nil
    key = current
    cache.subscribe(key, callback)
    callback(cache.get(key))
  end

  local function refresh_usage()
    sync_scope()
    if key and not closed then cache.refresh(key, fetch) end
  end

  local function reset_count(credit_id)
    local current = key and cache.get(key)
    local credits = current and current.fresh and current.report.reset_credits or nil
    for _, choice in ipairs(reset_choices(credits)) do
      if choice.id == credit_id then return choice.count end
    end
    return 0
  end

  local function available_choices()
    if entry and entry.redeeming then return {} end
    local out = {}
    for _, choice in ipairs(reset_choices(shown_credits)) do
      if reset_count(choice.id) > 0 then out[#out + 1] = choice end
    end
    return out
  end

  local function confirm_reset(choice)
    sync_scope()
    local credit_id = choice.id
    local count = reset_count(credit_id)
    if count <= 0 then
      smelt.notify.info("no usage limit resets are available", "usage")
      return
    end
    local confirmation_key = key
    local scope = smelt.auth.usage_scope(provider)
    local lines = { { { text = string.format("use 1 of %d %s %ss?", count, title, choice.label), style = { bold = true } } } }
    for sentence in tostring(choice.description or ""):gmatch("[^\n]+") do
      lines[#lines + 1] = { { text = sentence, style = MUTED } }
    end
    modal.open({
      name = RESET,
      title = "usage reset",
      lines = lines,
      actions = {
        { label = "use reset", value = "redeem" },
        { label = "cancel", value = "cancel" },
      },
      on_submit = function(value)
        if value ~= "redeem" or closed then return end
        sync_scope()
        if key ~= confirmation_key or reset_count(credit_id) <= 0 then
          smelt.notify.info("usage changed - refresh usage before using a reset", "usage")
          cache.prefetch(key, fetch)
          return
        end
        cache.redeem(key, credit_id, function(request_id)
          return smelt.auth.redeem_usage_reset(provider, {
            scope = scope, request_id = request_id, credit_id = credit_id,
          })
        end, function(message, err)
          if message then smelt.notify.info(message, "usage")
          else smelt.notify.error(err or "Reset unavailable - try again later.", "usage") end
          refresh_usage()
        end)
      end,
    })
  end

  -- One reset kind goes straight to the confirmation; several ask which first.
  local function redeem()
    local choices = available_choices()
    if #choices == 0 then
      smelt.notify.info("no usage limit resets are available", "usage")
      return
    end
    if #choices == 1 then return confirm_reset(choices[1]) end
    smelt.spawn(function()
      local items = {}
      for i, choice in ipairs(choices) do
        items[i] = { label = choice.label, mark = choice.count .. " left",
          desc = choice.refills and ("refills " .. choice.refills) or nil }
      end
      local options = sheet.choices(items)
      local picked = smelt.dialog.new({
        name = RESET_PICK, kind = "sheet", title = "usage reset", context = title,
        hints = { { "enter", "use" }, { "esc", "cancel" }, { "?", "keys" } },
        panels = { { options:node() } }, focus = options:win(),
      }):wait()
      if picked then confirm_reset(choices[picked.index]) end
    end)
  end

  local function context()
    if not provider then return provider_name(title) end
    local parts = { title }
    local report = entry and entry.report
    if report and report.plan then parts[#parts + 1] = report.plan end
    if entry and (entry.refreshing or entry.redeeming) then parts[#parts + 1] = "refreshing" end
    return table.concat(parts, sep())
  end

  local function hints()
    local out = {}
    if provider and not (entry and entry.redeeming) then out[#out + 1] = { action = "refresh" } end
    if #available_choices() > 0 then out[#out + 1] = { action = "redeem", label = "use reset" } end
    out[#out + 1] = { "f1", "keys" }
    return out
  end

  local function limits(width)
    local lines = { row_kit.section("limits", width) }
    if not provider then
      lines[#lines + 1] = row_kit.note("no plan limits for " .. provider_name(title))
      return lines
    end
    local report = entry and entry.report
    local label_w = row_kit.LABEL
    if report then
      local rows
      rows, label_w = limit_rows(report, width)
      if #rows == 0 then rows = { row_kit.note("no limits reported") } end
      row_kit.add(lines, entry.fresh and rows or dimmed(rows))
    elseif not (entry and entry.error) then
      lines[#lines + 1] = row_kit.note("loading" .. glyphs.ell)
    end
    if entry and entry.error then
      lines[#lines + 1] = {
        { text = glyphs.err .. " ", style = { fg = "ErrorMsg" } },
        { text = entry.error, style = { fg = "ErrorMsg" } },
      }
    end
    local resets = reset_rows(shown_credits, width, label_w)
    if #resets > 0 then
      lines[#lines + 1] = row_kit.blank()
      lines[#lines + 1] = row_kit.section("resets", width)
      row_kit.add(lines, (entry and entry.fresh) and resets or dimmed(resets))
    end
    return lines
  end

  local win, refresh = row_kit.body(limits)
  refresh_view = refresh
  local panel = { context = context, hints = hints, refresh = refresh_usage, redeem = redeem }
  view.provider = panel
  smelt.reg.new(function()
    closed = true
    if key then cache.unsubscribe(key, callback) end
    if view.provider == panel then view.provider = nil end
  end)
  if key then
    cache.subscribe(key, callback)
    cache.prefetch(key, fetch)
    smelt.timer.every(1000, function()
      sync_scope()
      cache.prefetch(key, fetch)
    end)
  end
  return win
end

local function pricing(width)
  local lines = { row_kit.section("session", width) }
  row_kit.add(lines, session_rows(width))
  lines[#lines + 1] = row_kit.blank()
  return lines
end

local function open_usage()
  -- A replacement provider owns its own actions. Only advertise and dispatch
  -- the built-in ones while its panel is mounted.
  local view = {}
  local function delegate(name)
    return function()
      if view.provider then return view.provider[name]() end
    end
  end
  smelt.ui.show({
    name = TARGET, kind = "view", height = "fit", title = "usage",
    context = delegate("context"), hints = delegate("hints"),
    panels = {
      { function() return (row_kit.body(pricing, { interactive = false })) end, name = "pricing", height = "fit" },
      { function() return provider_panel(view) end, name = "provider" },
    },
    scope = "usage",
    actions = { refresh = delegate("refresh"), redeem = delegate("redeem") },
  })
end

-- ── Startup prefetch ──────────────────────────────────────────────────

local function prefetch_active()
  local provider, _, api_base = usage_provider()
  if not provider then return end
  local key = usage_key(provider, api_base)
  cache.prefetch(key, function() return fetch_usage(provider, api_base, key) end)
end

smelt.events.on("ready", function()
  prefetch_active()
  smelt.signal.on("model", prefetch_active)
end)

smelt.cmd.register("usage", open_usage, { desc = "show session cost and active provider usage" })
smelt.cmd.register("cost", open_usage, { desc = "show session cost and active provider usage" })
