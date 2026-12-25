-- The statusline: a strip bar at the bottom of the screen.
--
-- The built-in sources, in display order (`slug`, `vim_mode`, `mode`,
-- `tps`, `procs`, `agents`, `permission`, `keymap`, `vim_pending`, `perf`,
-- `hints`, `cursor`), read engine state from signals plus
-- `smelt.session.status()` for values that carry pending/stale markers.
-- Plugins add sources with `smelt.statusline:add(name, fn)`, and replace or
-- remove a built-in one by its name.

local bar = require("smelt._bar")
local glyphs = require("smelt.chrome.glyphs")
local hints = require("smelt.chrome.hints")
local waiting = require("smelt.chrome.waiting")

-- ── built-in sources ────────────────────────────────────────────────

local function vim_group(label)
  if label == "INSERT" then return "SmeltVimInsert"
  elseif label == "VISUAL" or label == "V-LINE" then return "SmeltVimVisual"
  else return "SmeltVimNormal"
  end
end

local function signal(name) return smelt.signal.get(name) end

local sources = {}

local function define(name, signals, render)
  sources[#sources + 1] = { name, { render = render, signals = signals } }
end

-- The pill label: the worktree name inside a managed worktree, otherwise the
-- session slug when `show_slug` is on.
local function pill_label()
  local worktree = signal("cwd_worktree")
  if signal("cwd_managed_worktree") and worktree and worktree ~= "" then
    return glyphs.worktree .. " " .. worktree
  end
  local task_label = signal("task_label")
  if smelt.settings.show_slug and task_label and task_label ~= "" then return task_label end
end

-- Slug pill. SmeltSlug carries fg only; fall back to SmeltAccent's fg as the
-- pill bg when no explicit bg has been set (default), so `/color` (which
-- writes SmeltSlug.bg) and theme swaps both propagate naturally.
define("slug", { "task_label", "session_epoch", "cwd_managed_worktree", "cwd_worktree" }, function()
  local label = pill_label()
  if not label then return nil end
  local slug = smelt.theme.get("SmeltSlug") or {}
  local style = { hl_group = "SmeltSlug" }
  if not slug.bg then
    local accent = smelt.theme.get("SmeltAccent")
    if accent and accent.fg then
      style.bg = accent.fg
    end
  end
  return {
    text = " " .. label .. " ",
    style = style,
    priority = 5,
    truncatable = true,
  }
end)

define("vim_mode", { "vim_mode" }, function()
  local vim_label = signal("vim_mode")
  if not vim_label or vim_label == "" then return nil end
  return {
    text = " " .. vim_label .. " ",
    style = { hl_group = vim_group(vim_label) },
    priority = 3,
  }
end)

define("mode", { "mode", "mode_pending", "session_epoch" }, function()
  local status = smelt.session.status and smelt.session.status() or {}
  local mode = status.mode or {}
  local mode_name = mode.name or signal("mode")
  if not mode_name or mode_name == "" then return nil end
  local spec = smelt.mode.get(mode_name) or {}
  return {
    text = " " .. (spec.icon or "") .. mode_name .. (mode.marker or "") .. " ",
    style = { hl_group = spec.hl_group or "SmeltModeDefault" },
    priority = 1,
  }
end)

define("tps", { "tps" }, function()
  local tps = signal("tps") or 0
  if not smelt.settings.show_tps or tps <= 0 then return nil end
  return {
    text = string.format("%.1f tok/s", tps),
    style = { fg = "Comment" },
    priority = 4,
    separated = true,
  }
end)

define("procs", { "running_procs" }, function()
  local procs = signal("running_procs") or 0
  if procs <= 0 then return nil end
  return {
    text = procs == 1 and "1 proc" or (procs .. " procs"),
    style = { fg = "SmeltProcess", italic = false },
    priority = 2,
    separated = true,
  }
end)

define("agents", { "running_agents" }, function()
  local agents = signal("running_agents") or 0
  if agents <= 0 then return nil end
  return {
    text = agents == 1 and "1 agent" or (agents .. " agents"),
    style = { fg = "SmeltAgent", italic = false },
    priority = 2,
    separated = true,
  }
end)

-- The prompt says that the agent waits for the user. While a view covers the
-- prompt, the statusline says it.
define("permission", { "pending_interaction" }, function()
  if not waiting.covered() then return nil end
  local runs = waiting.runs()
  return runs and { runs = runs, priority = 2, separated = true }
end)

-- The keys typed so far of a pending chord, as in `ctrl+x …`.
define("keymap", { "keymap_pending" }, function()
  local keymap_pending = signal("keymap_pending")
  if not keymap_pending or keymap_pending == "" then return nil end
  local ok, label = pcall(smelt.keymap.label, keymap_pending)
  return {
    runs = {
      { text = ok and label or keymap_pending },
      { text = " " .. glyphs.ell, style = { fg = "Comment" } },
    },
    priority = 2,
    separated = true,
    align_right = true,
  }
end)

define("vim_pending", { "vim_pending_input" }, function()
  local vim_pending = signal("vim_pending_input")
  if not vim_pending or vim_pending == "" then return nil end
  return {
    text = vim_pending,
    priority = 2,
    separated = true,
    align_right = true,
  }
end)

-- While the timing inspector records frames: the last frames against the
-- 60 fps budget, context use and cache hits, as in
-- `frame ▂▃▂▄ 1.8ms  ctx 9%  cache 92%`.
local FRAME = "app:tick_compositor"
local BUDGET_US = 16667
local SPARK = { "▁", "▂", "▃", "▄", "▅", "▆", "▇", "█" }
local SAMPLE_MS = 500
local frames, sampled_at = {}, nil

local function sample_frames()
  local now = smelt.time.now_ms()
  if sampled_at and now - sampled_at < SAMPLE_MS then return end
  sampled_at = now
  for _, r in ipairs((smelt.perf.snapshot(24) or {}).durations or {}) do
    if r.label == FRAME and r.last_us then
      frames[#frames + 1] = r.last_us
      if #frames > #SPARK then table.remove(frames, 1) end
    end
  end
end

local function frame_level(us)
  if us > BUDGET_US then return "ErrorMsg" end
  if us > BUDGET_US / 2 then return "WarningMsg" end
  return "Comment"
end

local function percent(ratio) return string.format("%d%%", math.floor(ratio * 100 + 0.5)) end

define("perf", nil, function(ctx)
  if not smelt.perf.enabled() then
    frames, sampled_at = {}, nil
    return nil
  end
  sample_frames()
  ctx.invalidate_after(SAMPLE_MS)
  if #frames == 0 then return nil end
  local peak, spark = 0, {}
  for i, us in ipairs(frames) do
    peak = math.max(peak, us)
    spark[i] = SPARK[math.max(1, math.min(#SPARK, math.ceil(us / BUDGET_US * #SPARK)))]
  end
  local muted = { fg = "Comment" }
  local runs = {
    { text = "frame ", style = muted },
    { text = table.concat(spark), style = { fg = frame_level(peak) } },
    { text = string.format(" %.1fms", frames[#frames] / 1000) },
  }
  local context = (smelt.session.status() or {}).context or {}
  if context.tokens and context.window and context.window > 0 then
    runs[#runs + 1] = { text = "  ctx ", style = muted }
    runs[#runs + 1] = { text = percent(context.tokens / context.window) }
  end
  local hit = ((smelt.session.info() or {}).tokens or {}).cache_hit_ratio
  if hit then
    runs[#runs + 1] = { text = "  cache ", style = muted }
    runs[#runs + 1] = { text = percent(hit) }
  end
  return { runs = runs, priority = 3, separated = true, align_right = true }
end)

-- What an action in the open view just did, such as `✓ output copied`. It
-- takes the place of the keys for a moment.
local NOTICE_MS = 2000
local notice, notice_timer

define("notice", nil, function()
  if not notice then return nil end
  return {
    runs = {
      { text = glyphs.ok, style = { fg = "SmeltSuccess" } },
      { text = " " .. notice, style = { fg = false } },
    },
    priority = 2,
    separated = true,
    align_right = true,
  }
end)

-- The main keys of the focused surface. They take the cursor's place. They
-- drop before every other item when space runs out: the middle ones first,
-- then the last one (`f1`).
local HINT_PRIORITY = 6

define("hints", nil, function()
  if notice then return nil end
  local current = hints.current()
  if not current then return nil end
  local items = {}
  for i, hint in ipairs(current) do
    items[i] = {
      runs = hints.runs(hint),
      priority = i < #current and HINT_PRIORITY + i or HINT_PRIORITY,
      separated = true,
      align_right = true,
    }
  end
  return items
end)

define("cursor", { "cursor_pos", "viewport_pos", "input_epoch" }, function()
  if notice or hints.current() then return nil end
  local pos = signal("cursor_pos")
  if not pos or not pos.line or pos.line <= 0 then return nil end
  local viewport = signal("viewport_pos")
  local scroll_pct = pos.scroll_pct or 0
  if smelt.focus() == "transcript" and viewport and viewport.scroll_pct then
    scroll_pct = viewport.scroll_pct
  end
  return {
    text = string.format("%d:%d %d%%", pos.line, pos.col or 1, scroll_pct),
    style = { fg = "Comment" },
    priority = 3,
    separated = true,
    align_right = true,
  }
end)

--- Bottom bar. Sources in display order: `slug` (worktree or session),
--- `vim_mode`, `mode`, `tps`, `procs`, `agents`, `permission`, `keymap`,
--- `vim_pending`, `perf` (frame timing), `notice`, `hints` and `cursor`.
--- Set `row = 2` or higher to add rows.
---@tier ui_host
---@type smelt.bar.Bar
smelt.statusline = bar.new({
  name = "smelt.statusline",
  layout = "strip",
  bg = "SmeltStatusBg",
  separator = "  ",
  sources = sources,
})

smelt.events.on("view_notice", function(text)
  if notice_timer then notice_timer:remove() end
  notice = text
  notice_timer = smelt.timer.after(NOTICE_MS, function()
    notice, notice_timer = nil, nil
    smelt.statusline:invalidate()
  end)
  smelt.statusline:invalidate()
end)

return smelt.statusline
