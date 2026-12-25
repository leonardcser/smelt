-- Reasoning presentation is a portable bar source, separate from model identity.
local fx = require("smelt.fx")

local styles = {
  low = "SmeltReasonLow",
  medium = "SmeltReasonMedium",
  high = "SmeltReasonHigh",
  xhigh = "SmeltReasonMax",
  max = "SmeltReasonMax",
  ultra = "SmeltReasonUltra",
  persistent = "SmeltReasonPersistent",
}
local selected, selected_at, session
local ready = false

local function idle()
  return not smelt.engine.state().turn_active and not smelt.work.is_busy()
end

-- Startup, reload and session restoration show the resting label. Only a
-- change within the current session can start a sweep.
smelt.events.on("ready", function()
  selected, selected_at, session = smelt.signal.get("reasoning"), nil, smelt.session.id()
  ready = true
end)
smelt.signal.on("session_epoch", function()
  local current = smelt.session.id()
  if current ~= session then
    selected, selected_at, session = smelt.signal.get("reasoning"), nil, current
  end
end)
smelt.signal.on("reasoning", function(effort)
  local current = smelt.session.id()
  selected_at = ready and session == current and selected ~= nil and effort ~= selected and idle()
    and smelt.time.monotonic_ms() or nil
  selected, session = effort, current
end)
smelt.signal.on("work_state", function()
  if not idle() then selected_at = nil end
end)
smelt.events.on("turn_start", function() selected_at = nil end)
smelt.prompt.win:on("text_changed", function()
  if selected_at and not smelt.prompt.is_modal() and smelt.prompt.text() ~= "" then selected_at = nil end
end)

---@class smelt.reasoning.SourceOpts
---@field styles? table<string, smelt.Style|string> Per-effort style overrides. Unknown efforts use Comment.
---@field animate? string[]|false Efforts that sweep once on selection. Defaults to { "persistent" }; false disables motion.
---@field duration_ms? number Sweep duration in milliseconds, greater than zero. Defaults to 900.
---@field width? number Highlight width in terminal cells, greater than zero. Defaults to 3.
---@field highlight? smelt.Color Highlight color. Defaults to SmeltReasonHighlight.

--- Create a portable reasoning bar source, including pending-change markers.
--- The highlight sweeps once on selection, never on startup or reload, and
--- stops when typing or work begins. Colors repaint without laying out text.
--- Replace the default with `smelt.prompt.top:add("reasoning", smelt.reasoning.source(opts))`.
---@tier ui_host
---@type fun(opts?: smelt.reasoning.SourceOpts): smelt.bar.Source
function smelt.reasoning.source(opts)
  opts = __smelt_internal.options("smelt.reasoning.SourceOpts", opts)
  local duration, width = opts.duration_ms or 900, opts.width or 3
  assert(duration > 0 and duration < math.huge, "duration_ms must be finite and positive")
  assert(width > 0 and width < math.huge, "width must be finite and positive")
  local animated = {}
  if opts.animate ~= false then
    for _, effort in ipairs(opts.animate or { "persistent" }) do animated[effort] = true end
  end
  return {
    signals = { "model", "reasoning", "reasoning_pending", "session_epoch", "work_state", "tokens_used" },
    render = function()
      local status = smelt.session.status and smelt.session.status() or {}
      local model = status.model or smelt.signal.get("model")
      if not model or model == "" then return nil end
      local reasoning = status.reasoning or {}
      local effort = reasoning.effort or smelt.signal.get("reasoning")
      if not effort or effort == "off" then return nil end
      local item = {
        text = effort .. (reasoning.marker or ""),
        style = (opts.styles or {})[effort] or styles[effort] or "Comment",
        priority = 3,
        align_right = true,
      }
      local began = selected_at
      if not animated[effort] or effort ~= selected or not began or not idle()
        or session ~= smelt.session.id() or smelt.time.monotonic_ms() - began >= duration then
        return item
      end
      local cells = smelt.text.width(effort)
      item.paint = function(slice, ctx)
        if selected_at ~= began or selected ~= effort or not idle() then return end
        local age = smelt.time.monotonic_ms() - began
        if age < 0 or age >= duration then return end
        local radius = width / 2
        local center = -radius + (cells - 1 + width) * age / duration
        local highlight = smelt.theme.rgb(opts.highlight or "SmeltReasonHighlight")
        for x = 0, math.min(cells, slice:width()) - 1 do
          local distance = math.abs(x - center) / radius
          if distance < 1 then
            local strength = (1 + math.cos(distance * math.pi)) / 2
            local base = smelt.theme.rgb(slice:get(x, 0).fg)
            slice:patch_style(x, 0, 1, 1, { fg = fx.mix(base, highlight, strength) })
          end
        end
        ctx.invalidate_after(math.min(33, math.ceil(duration - age)))
      end
      return item
    end,
  }
end

return smelt.reasoning.source
