-- Session metadata and lifecycle commands: /session, /clear, /new, /fork, /branch.

local glyphs = require("smelt.chrome.glyphs")
local spans = require("smelt.widgets.spans")
local rows = require("smelt.widgets.rows")

local TARGET = smelt.ui.declare("session", { host = "viewer", panels = { "info" } })

smelt.cmd.register('control', function(ctx)
  local args = ctx.args[1]
  local enabled
  if args == 'on' or args == 'off' then
    enabled = args == 'on'
  elseif args and args ~= '' then
    smelt.notify.error('usage: /control [on|off]')
    return
  end
  local active = smelt.session.control(enabled)
  smelt.notify.info('Local session control: ' .. (active and 'on' or 'off'))
end, { description = 'show or change local session control', args = { '[on|off]' } })

smelt.keymap.scope("session.info", {
  description = "/session viewer",
  extends = "dialog.view",
  actions = {
    copy    = "Copy session metadata",
    copy_id = "Copy the session id",
  },
  keys = {
    { "n", "y", "copy" },
    { "n", "c", "copy_id" },
  },
})

local MUTED = rows.MUTED
local fmt_tokens = smelt.text.format_tokens

local function present(v) return v ~= nil and v ~= "" end

local function when(ms)
  ms = tonumber(ms)
  if not ms or ms <= 0 then return nil end
  return smelt.time.format("%Y-%m-%d %H:%M", { at = ms })
end

local function joined(parts) return table.concat(parts, " " .. glyphs.sep .. " ") end

-- Sections of `{ label, value, opts? }` rows; empty values are left out.
local function sections(info)
  local wt = info.worktree or {}
  local tokens = info.tokens or {}
  local status = smelt.session.status() or {}
  local context = status.context or {}
  local mode = status.mode or {}
  local reasoning = status.reasoning or {}
  local compact = smelt.state.get("compact")

  local out = {}
  local function section(label) out[#out + 1] = { label = label, rows = {} } end
  local function row(label, value, opts)
    if present(value) then table.insert(out[#out].rows, { label, tostring(value), opts }) end
  end

  section(nil)
  row("title", info.title)
  row("id", info.id, { cut = "right" })
  row("parent", info.parent_id)
  row("created", when(info.created_at_ms))
  row("updated", when(info.updated_at_ms))

  section("workspace")
  row("cwd", spans.path(smelt.os.cwd()), { cut = "left" })
  if wt.managed then
    row("worktree", wt.name)
    row("path", spans.path(wt.path), { cut = "left" })
  end
  row("project", wt.project)
  row("branch", wt.branch)
  row("artifacts", spans.path(info.artifact_dir), { cut = "right" })

  section("agent")
  row("model", smelt.signal.get("model"))
  row("provider", status.provider)
  row("api", status.api_base, { cut = "left" })
  row("mode", present(mode.name) and (mode.name .. (mode.marker or "")) or nil)
  row("reasoning", present(reasoning.effort) and (reasoning.effort .. (reasoning.marker or "")) or nil)

  section("usage")
  local used = tonumber(context.tokens or context.previous_tokens) or 0
  local window = tonumber(context.window) or 0
  out[#out].context = { used = used, window = window, stale = context.stale }
  row("input", fmt_tokens(tonumber(tokens.input) or 0))
  row("output", fmt_tokens(tonumber(tokens.output) or 0))
  if (tonumber(tokens.cached_input) or 0) > 0 then row("cached", fmt_tokens(tokens.cached_input)) end
  if (tonumber(tokens.reasoning) or 0) > 0 then row("reasoning", fmt_tokens(tokens.reasoning)) end
  row("cost", smelt.text.format_cost(tonumber(status.cost) or 0))
  local total = compact.total or 0
  if total > 0 then
    local parts = { tostring(total) }
    for _, key in ipairs({ "auto", "manual", "recovery" }) do
      if (compact[key] or 0) > 0 then parts[#parts + 1] = compact[key] .. " " .. key end
    end
    row("compactions", joined(parts))
  end
  if (compact.failures or 0) > 0 then
    row("failed", joined({ tostring(compact.failures), (compact.consecutive_failures or 0) .. " in a row" }), { style = { fg = "ErrorMsg" } })
  end

  section("history")
  row("turns", info.turn_count or 0)
  row("messages", info.message_count or 0)
  row("items", info.history_count or 0)
  row("first prompt", info.first_user_message)
  return out
end

local function context_row(ctx, width)
  if ctx.window <= 0 then
    return rows.kv(width, "context", fmt_tokens(ctx.used) .. (ctx.stale and "?" or ""))[1]
  end
  local ratio = ctx.used / ctx.window
  local value = fmt_tokens(ctx.used) .. (ctx.stale and "?" or "") .. " / " .. fmt_tokens(ctx.window)
  local pct = string.format("%d%%", math.floor(ratio * 100 + 0.5))
  local bar_w = math.max(4, math.min(24, width - rows.LABEL - 2 - smelt.text.width(value) - 2 - #pct - 2))
  local line = { { text = rows.fit("context", rows.LABEL) .. "  ", style = MUTED } }
  rows.add(line, rows.meter(ratio, bar_w))
  line[#line + 1] = { text = "  " .. value }
  line[#line + 1] = { text = "  " .. pct, style = MUTED }
  return line
end

local function session_lines(data, width)
  local lines = {}
  for _, sec in ipairs(data) do
    if #sec.rows > 0 or sec.context then
      if sec.label then
        if #lines > 0 then lines[#lines + 1] = rows.blank() end
        lines[#lines + 1] = rows.section(sec.label, width)
      end
      if sec.context then lines[#lines + 1] = context_row(sec.context, width) end
      for _, r in ipairs(sec.rows) do
        rows.add(lines, rows.kv(width, r[1], r[2], r[3]))
      end
    end
  end
  return lines
end

local function plain_text(data)
  local out = {}
  for _, sec in ipairs(data) do
    if sec.label then out[#out + 1] = "\n[" .. sec.label .. "]" end
    if sec.context then
      out[#out + 1] = "context  " .. sec.context.used .. " / " .. sec.context.window
    end
    for _, r in ipairs(sec.rows) do out[#out + 1] = r[1] .. "  " .. r[2] end
  end
  return table.concat(out, "\n") .. "\n"
end

smelt.cmd.register("session", function()
  local info = smelt.session.info()
  local data = sections(info)
  smelt.ui.show({
    name = TARGET, data = info,
    kind = "view", height = "fit",
    title = "session",
    context = info.id and info.id:sub(1, 8) or nil,
    hints = { { action = "copy_id", label = "copy id" }, { action = "copy", label = "copy all" }, { "f1", "keys" } },
    panels = { { function()
      return (rows.body(function(width) return session_lines(data, width) end))
    end, name = "info" } },
    scope = "session.info",
    actions = {
      copy_id = function()
        smelt.clipboard.write(info.id or "")
        smelt.notify.success("session id copied")
      end,
      copy = function()
        smelt.clipboard.write(plain_text(data))
        smelt.notify.success("session metadata copied")
      end,
    },
  })
end, { description = "show current session metadata" })

smelt.cmd.register("retry-save", function()
  if smelt.session.retry_persistence() then
    smelt.notify.info("retrying session persistence")
  else
    smelt.notify.info("session persistence is not blocked")
  end
end, { description = "retry blocked session persistence" })

smelt.cmd.register("clear", function()
  smelt.session.reset()
end, { description = "start new conversation" })

smelt.cmd.register("new", function()
  smelt.session.reset()
end, { description = "start new conversation" })

smelt.cmd.register("fork", function()
  smelt.session.fork()
end, { description = "fork current session", busy = "reject" })

smelt.cmd.register("branch", function()
  smelt.session.fork()
end, { description = "fork current session", busy = "reject" })
