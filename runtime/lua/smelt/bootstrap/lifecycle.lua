-- Keep guards active even when a plugin replaces the quit commands.
local checks = require("smelt.ui.registry").new()

--- Options of `smelt.exit_check`.
---@class smelt.ExitCheckOpts
---@field reload? boolean The work is lost with the current Lua state too. Lua reloads, workspace changes and `smelt.restart()` then fail with the reason, and upgrades wait to restart.

--- Return a short reason from `check()`, such as `"tests running"`, to require
--- a second quit within five seconds, or `nil` to allow quitting.
--- `smelt.quit()` bypasses all checks. Reuse a name to override a check,
--- including `turn`, `processes` or `stash`. Remove the registration to
--- restore the previous check, or pass `nil` to disable it.
---@type fun(name: string, check: (fun(): string?)?, opts?: smelt.ExitCheckOpts): smelt.Reg?
function smelt.exit_check(name, check, opts)
  if type(name) ~= "string" or name == "" then error("check name must be a non-empty string", 2) end
  if check == nil then checks:remove(name); return nil end
  if type(check) ~= "function" then error("check must be a function or nil", 2) end
  opts = __smelt_internal.options("smelt.ExitCheckOpts", opts)
  return checks:add({ name = name, check = check, reload = opts.reload })
end

local lifecycle = {}
__smelt_internal.lifecycle = lifecycle

-- What speaks against an `exit`: "quit" of the user, "stop" by a controller, or
-- "reload" of this Lua state. A broken check says so. It only holds back a
-- controller, which cannot see that.
function lifecycle.exit_reasons(exit)
  local reasons = {}
  for _, entry in ipairs(checks) do
    if exit ~= "reload" or entry.reload then
      local ok, reason = pcall(entry.check)
      if not ok then
        smelt.notify.error("check " .. entry.name .. ": " .. tostring(reason))
        reason = exit == "stop" and "a broken check" or nil
      end
      if reason then reasons[#reasons + 1] = tostring(reason) end
    end
  end
  return reasons
end

-- The same as one text, or nil.
function lifecycle.exit_reason(exit)
  local reasons = lifecycle.exit_reasons(exit)
  return #reasons > 0 and table.concat(reasons, ", ") or nil
end
