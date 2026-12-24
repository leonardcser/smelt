-- Built-in /reload command. Reads the config, the prompt inputs and the active
-- model's context-window limit again without restarting smelt.
--
--   /reload      reload, and the session once the running turn ends
--   /reload now  reload the session before the turn's next model request
--   /reload all  the same as /reload in every open session

local glyphs = require("smelt.chrome.glyphs")

-- The user asked for the reload now: an idle session closes its dialogs so
-- the reload can run, and a busy one says what waits.
local function reload(opts)
  local now = opts and opts.now
  if smelt.engine.state().turn_active then
    smelt.notify.info(now and "the session reloads before the next model request"
      or "the session reloads after this turn " .. glyphs.sep .. " /reload now to do it sooner")
  elseif smelt.work.is_busy() then
    smelt.notify.info("reload queued until agent is idle")
  else
    __smelt_internal.dialog.__close_all()
  end
  smelt.reload(opts)
end

-- `/reload all` writes a new value, which every session sees, this one too.
local shared = smelt.state.persistent("reload")
if smelt.frontend.runs_session() then
  shared:on_change("requested_at_ms", function() smelt.reload() end)
end

local actions = {
  [""] = function() reload() end,
  now = function() reload({ now = true }) end,
  all = function()
    local ok, err = pcall(shared.set, shared, "requested_at_ms", smelt.time.now_ms())
    if not ok then return smelt.notify.error("cannot reach the other sessions: " .. tostring(err)) end
    smelt.notify.info("every session reloads once it is idle")
  end,
}

smelt.cmd.register("reload", function(ctx)
  local action = actions[ctx.args[1] or ""]
  if not action then return smelt.notify.warn("usage: /reload [now|all]") end
  action()
end, {
  description = "reload config and model context limit",
  args = { "now", "all" },
  busy = "run",
})

smelt.keymap.set("", "<F5>", function() reload() end)
