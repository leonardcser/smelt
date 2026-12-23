-- Built-in /reload command. Refreshes Lua config, prompt inputs, and the
-- active model's context-window limit without restarting smelt.

-- The user asked for the reload now: an idle session closes its dialogs so
-- the reload can run, and a busy one says the reload waits.
local function reload()
  if smelt.engine.state().turn_active or smelt.work.is_busy() then
    smelt.notify.info("reload queued until agent is idle")
  else
    __smelt_internal.dialog.__close_all()
  end
  smelt.reload()
end

smelt.cmd.register("reload", reload, { description = "reload config and model context limit", busy = "run" })

smelt.keymap.set("", "<F5>", reload)
