-- Quitting: /exit, /quit, :q and Ctrl+C on an idle, empty prompt. Quitting
-- takes a second request while a check names something that would be lost.

local glyphs = require("smelt.chrome.glyphs")

-- A second request within this window quits.
local CONFIRM_MS = 3000
local armed_until = 0

local checks = require("smelt.ui.registry").new()

--- Return a short reason from `check()` to require a second quit within three
--- seconds, or `nil` to allow quitting. `smelt.quit()` bypasses all checks.
--- Reuse a name to override a check, including `processes` or `stash`.
--- Remove the registration to restore the previous check, or pass `nil` to disable it.
---@tier ui_host
---@type fun(name: string, check: (fun(): string?)?): smelt.Reg?
function smelt.quit_check(name, check)
  if type(name) ~= "string" or name == "" then
    error("smelt.quit_check: name must be a non-empty string", 2)
  end
  if check == nil then
    checks:remove(name)
    return nil
  end
  if type(check) ~= "function" then error("smelt.quit_check: check must be a function or nil", 2) end
  return checks:add({ name = name, check = check })
end

smelt.quit_check("processes", function()
  local count = #smelt.process.list()
  if count > 0 then return count .. (count == 1 and " command running" or " commands running") end
end)

smelt.quit_check("stash", function()
  if smelt.prompt.has_stash() then return "a stashed prompt" end
end)

-- Whether a request to quit goes through. The first one that a check has a
-- reason against shows the reasons instead.
function __smelt_internal.prompt.confirm_quit()
  if smelt.time.monotonic_ms() < armed_until then return true end
  local reasons = {}
  for _, entry in ipairs(checks) do
    local ok, reason = pcall(entry.check)
    if not ok then
      smelt.notify.error("quit check " .. entry.name .. ": " .. tostring(reason))
    elseif reason then
      reasons[#reasons + 1] = tostring(reason)
    end
  end
  if #reasons == 0 then return true end
  armed_until = smelt.time.monotonic_ms() + CONFIRM_MS
  reasons[#reasons + 1] = "ctrl+c again to quit"
  smelt.notify.warn(table.concat(reasons, " " .. glyphs.sep .. " "))
  return false
end

local function quit()
  if __smelt_internal.prompt.confirm_quit() then smelt.quit() end
end

smelt.cmd.register("exit",  quit, { desc = "exit the app" })
smelt.cmd.register("quit",  quit, { desc = "exit the app" })
smelt.cmd.register("q",     quit, { hidden = true })
smelt.cmd.register("qa",    quit, { hidden = true })
smelt.cmd.register("wq",    quit, { hidden = true })
smelt.cmd.register("wqa",   quit, { hidden = true })
