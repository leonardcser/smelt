-- Built-in `smelt_reload` agent tool. Reloads smelt's Lua config and agent
-- inputs, as `/reload` does, so edits made earlier in the turn take effect
-- without a process restart.
--
-- The host owns the reload and runs it at the next safe idle point, after
-- the current turn and any modal callbacks have unwound. Headless runs have
-- no such host, so the tool is interactive-only.

smelt.tools.register({
  name = "smelt_reload",
  description = "Reload runtime, trusted Lua config, AGENTS.md and skills after this turn. Call once at turn end after editing ~/.config/smelt/ or ./.smelt/.",
  headless = false,
  parameters = { type = "object", properties = {} },
  -- Reloading runs the user's own config, not files the agent wrote: it
  -- runs freely from apply mode up.
  access = "write",
  paths = function() return {} end,
  summary = function() return "schedule end-of-turn reload" end,
  execute = function()
    if smelt.reload() then
      return "reload scheduled; config changes will apply when this turn completes"
    end
    return "reload already scheduled"
  end,
})
