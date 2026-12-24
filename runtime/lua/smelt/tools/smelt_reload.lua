-- Built-in `smelt_reload` agent tool. Reloads smelt's Lua config and agent
-- inputs, as `/reload` does, so edits made earlier in the turn take effect
-- without a process restart.
--
-- The host owns the reload and runs it at the next safe point, after any
-- modal callbacks have unwound. Headless runs have no such host, so the tool
-- is interactive-only.

smelt.tools.register({
  name = "smelt_reload",
  description = "Reload trusted Lua config, AGENTS.md and skills after editing ~/.config/smelt/ or ./.smelt/. Applies after this turn, so call it once at turn end. With `now`, applies before your next step, to use or test the change in this turn.",
  headless = false,
  parameters = {
    type = "object",
    properties = {
      now = { type = "boolean", description = "Apply before the next step instead of after the turn" },
    },
  },
  -- Reloading runs the user's own config, not files the agent wrote: it
  -- runs freely from apply mode up.
  access = "write",
  paths = function() return {} end,
  summary = function(args) return args.now and "reload before the next step" or "schedule end-of-turn reload" end,
  execute = function(args)
    local new = smelt.reload({ now = args.now })
    if args.now then return "reload scheduled; config changes apply before your next step" end
    if new then return "reload scheduled; config changes will apply when this turn completes" end
    return "reload already scheduled"
  end,
})
