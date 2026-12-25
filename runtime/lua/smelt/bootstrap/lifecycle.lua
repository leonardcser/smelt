-- Keep guards active even when a plugin replaces the quit commands.
local registry = require("smelt.ui.registry")
local quit_checks, unsaved_checks = registry.new(), registry.new()

local function register(list, name, check)
  if type(name) ~= "string" or name == "" then error("check name must be a non-empty string", 3) end
  if check == nil then list:remove(name); return nil end
  if type(check) ~= "function" then error("check must be a function or nil", 3) end
  return list:add({ name = name, check = check })
end

-- Append the reasons of `list` to `reasons`. A broken check says so. Only
-- `strict` lets it hold smelt back.
local function collect(list, reasons, strict)
  for _, entry in ipairs(list) do
    local ok, reason = pcall(entry.check)
    if not ok then
      smelt.notify.error("check " .. entry.name .. ": " .. tostring(reason))
      if strict then reasons[#reasons + 1] = "a broken check" end
    elseif reason then
      reasons[#reasons + 1] = tostring(reason)
    end
  end
  return reasons
end

--- Return a short reason from `check()` to require a second quit within five
--- seconds, or `nil` to allow quitting. `smelt.quit()` bypasses all checks.
--- Reuse a name to override a check, including `turn`, `processes` or `stash`.
--- Remove the registration to restore the previous check, or pass `nil` to disable it.
--- For work that would be lost, use `smelt.unsaved_check`.
---@tier ui_host
---@type fun(name: string, check: (fun(): string?)?): smelt.Reg?
function smelt.quit_check(name, check)
  return register(quit_checks, name, check)
end

--- Return a short reason from `check()` while there is work that ending the
--- current Lua state would lose, such as `"unsaved notes"`, or `nil`.
--- Quitting then takes a second request, as with `smelt.quit_check`. Lua
--- reloads, workspace changes and `smelt.restart()` fail with the reason, and
--- upgrades wait to restart. Remove the registration or pass `nil` to disable
--- the check.
---@tier ui_host
---@type fun(name: string, check: (fun(): string?)?): smelt.Reg?
function smelt.unsaved_check(name, check)
  return register(unsaved_checks, name, check)
end

-- What ending this Lua state would lose, or nil.
function __smelt_internal.prompt.unsaved_reason()
  return collect(unsaved_checks, {})[1]
end

-- Why a controller may not quit, or nil. It cannot see the notice or confirm
-- it, so any reason refuses it.
function __smelt_internal.prompt.quit_reason()
  local reasons = collect(unsaved_checks, collect(quit_checks, {}, true), true)
  if #reasons > 0 then return table.concat(reasons, ", ") end
end

-- A second request within this window quits.
local CONFIRM_MS = 5000
local armed_until = 0

-- Whether the next request quits. Ctrl+C then quits during a turn too, instead
-- of stopping the turn.
function __smelt_internal.prompt.quit_armed()
  return smelt.time.monotonic_ms() < armed_until
end

-- Whoever sends a message goes on with the session.
smelt.events.on("prompt_submit", function() armed_until = 0 end)

function __smelt_internal.prompt.confirm_quit()
  if __smelt_internal.prompt.quit_armed() then return true end
  local reasons = collect(unsaved_checks, collect(quit_checks, {}))
  if #reasons == 0 then return true end
  armed_until = smelt.time.monotonic_ms() + CONFIRM_MS
  reasons[#reasons + 1] = "ctrl+c again to quit"
  local glyphs = require("smelt.chrome.glyphs")
  smelt.notify.warn(table.concat(reasons, " " .. glyphs.sep .. " "))
  return false
end
