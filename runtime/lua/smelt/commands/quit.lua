-- Leaving smelt. /detach keeps the session running without its terminal.
-- Quitting: /exit, /quit, :q and Ctrl+C on an idle, empty prompt. Quitting
-- takes a second request while a check names something that would be lost.

smelt.quit_check("turn", function()
  if smelt.engine.state().turn_active then return "the agent is working, /detach keeps it running" end
end)

smelt.quit_check("processes", function()
  local count = smelt.signal.get("running_procs") or 0
  if count > 0 then return count .. (count == 1 and " command running" or " commands running") end
end)

if smelt.frontend.shows_ui() then
  smelt.quit_check("programs", function()
    local count = #smelt.program.list()
    if count > 0 then return count .. (count == 1 and " program running in a window" or " programs running in windows") end
  end)

  smelt.quit_check("stash", function()
    if smelt.prompt.has_stash() then return "a stashed prompt" end
  end)
end

local function quit()
  if __smelt_internal.lifecycle.confirm_quit() then smelt.quit() end
end

smelt.cmd.register("exit",  quit, { description = "exit the app" })
smelt.cmd.register("quit",  quit, { description = "exit the app" })
smelt.cmd.register("q",     quit, { hidden = true })
smelt.cmd.register("qa",    quit, { hidden = true })
smelt.cmd.register("wq",    quit, { hidden = true })
smelt.cmd.register("wqa",   quit, { hidden = true })

smelt.cmd.register("detach", function() smelt.detach() end, {
  description = "leave the session running in the background",
  busy = "run",
})
