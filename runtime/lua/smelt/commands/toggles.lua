-- `/thinking` folds or unfolds thinking blocks for the current session.

local function thinking(ctx)
  local arg = ctx.args[1]
  local action = "toggle"
  if arg and arg ~= "" then
    action = arg:lower()
  end
  if action == "on" or action == "open" or action == "show" then
    action = "open"
  elseif action == "off" or action == "close" or action == "hide" then
    action = "close"
  elseif action ~= "toggle" and action ~= "peek" then
    smelt.notify.error("usage: /thinking [open|close|peek|toggle]")
    return
  end
  local changed = smelt.transcript.fold({ kind = "thinking" }, action)
  local label = action == "toggle" and "toggled" or action
  smelt.notify.info("thinking blocks: " .. (changed and label or "unchanged"))
end

if smelt.frontend.is_interactive() then
  smelt.cmd.register("thinking", thinking, {
    description = "set thinking block view state", args = { "open", "close", "peek", "toggle" },
  })
end

smelt.cmd.register("mode", function(ctx)
  local arg = ctx.args[1]
  if #ctx.args ~= 1 then error("usage: /mode NAME", 0) end
  smelt.mode.set(arg)
end, {
  description = "select agent mode", args = { "NAME" }, args_fn = smelt.mode.cycle_list,
  headless = true, control = true, busy = "reject",
})

-- `/fast` - toggle accelerated inference for the current session.
smelt.cmd.register("fast", function(ctx)
  if #ctx.args > 1 then error("usage: /fast [on|off|toggle]", 0) end
  local arg = ctx.args[1]
  local fast = smelt.model.fast()
  if not fast.supported then
    error("fast mode is not supported by the current model", 0)
  end

  local enabled
  if not arg or arg == "" or arg:lower() == "toggle" then
    enabled = not fast.active
  elseif arg:lower() == "on" then
    enabled = true
  elseif arg:lower() == "off" then
    enabled = false
  else
    error("usage: /fast [on|off|toggle]", 0)
  end

  smelt.model.set_fast(enabled)
  smelt.notify.info("fast mode: " .. (enabled and "on" or "off"))
end, { headless = true, control = true, description = "toggle accelerated inference", args = { "on", "off", "toggle" } })

-- `/reasoning` - select a native effort supported by the active model.
local function reasoning_items()
  local options = smelt.reasoning.options()
  local current = smelt.signal.get("reasoning")
  local items = {}
  for _, effort in ipairs(options.efforts) do
    items[#items + 1] = {
      label = effort, current = effort == current,
      description = effort == options.default and "default" or nil,
      search_terms = effort == current and "current" or nil,
    }
  end
  return items
end

local function set_reasoning(effort)
  smelt.reasoning.set(effort)
  smelt.notify.info("reasoning effort: " .. smelt.signal.get("reasoning"))
end

smelt.cmd.register_picker("reasoning", {
  description = "select reasoning effort", headless = true, control = true, args = { "LEVEL" },
  args_fn = function() return smelt.reasoning.options().efforts end,
  items = reasoning_items,
  apply = set_reasoning,
  prepare = function()
    if not smelt.signal.get("model") then
      smelt.notify.info("no model selected")
    elseif #smelt.reasoning.options().efforts == 0 then
      smelt.notify.info("reasoning levels unknown; use /reasoning <effort> to set explicitly")
    end
  end,
  on_enter = function(item) set_reasoning(item.label) end,
})
