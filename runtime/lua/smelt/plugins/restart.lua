-- Restart plugin: replaces smelt with the version installed on disk and resumes the session.
--
-- A restart keeps the unsent prompt and the stash, and runs servers and other
-- commands the agent left running again. It happens once the user asks for
-- it, or by itself once the upgrade plugin reports a version to follow. Either
-- way it waits until nothing runs or waits and the user has left the terminal
-- (unfocused, or no input for a while).
--
-- Commands:
--   /restart         restart once nothing runs
--   /restart now     stop what runs and restart
--   /restart all     the same as /restart in every open session
--   /restart cancel  stop waiting to restart

-- How long without input counts as away while the terminal keeps focus.
local AWAY_MS = 10 * 60 * 1000
local POLL_MS = 15 * 1000
-- The same for a restart the user asked for. It only avoids cutting off a
-- word they are typing.
local REQUESTED_AWAY_MS = 3 * 1000
local REQUESTED_POLL_MS = 2 * 1000

local executable = require("smelt.executable")
local glyphs = require("smelt.chrome.glyphs")
local idle = require("smelt.idle")

local M = {}

-- `requested`: the user asked for a restart. `skipped`: the version this
-- session does not restart into by itself anymore.
local session = smelt.state.get("restart")

-- The installed version when it is not the running one, and whether to restart
-- into it without being asked.
local target, automatic = nil, false
local listener = function() end

local function wanted()
  return session.requested or (automatic and session.skipped ~= target)
end

local function count(n, noun) return n .. " " .. noun .. (n == 1 and "" or "s") end

-- The commands, programs in windows and agents a restart waits for, such as
-- "1 command and 2 agents". It runs servers again instead.
local function running_work()
  local commands = 0
  for _, job in ipairs(smelt.process.list()) do
    if job.awaited then commands = commands + 1 end
  end
  local programs = #smelt.program.list()
  local agents = smelt.signal.get("running_agents") or 0
  local work = {}
  if commands > 0 then work[#work + 1] = count(commands, "command") end
  if programs > 0 then work[#work + 1] = count(programs, "program") end
  if agents > 0 then work[#work + 1] = count(agents, "agent") end
  local last = table.remove(work)
  if #work > 0 then return table.concat(work, ", ") .. " and " .. last end
  return last
end

-- What a restart would lose, which only the user can settle, or nil.
local function unsent_reason()
  if #smelt.prompt.queued() > 0 then return "prompts are queued" end
  local unsaved = __smelt_internal.prompt.unsaved_reason()
  if unsaved then return unsaved .. " would be lost" end
end

-- Why this session cannot restart now, or nil.
local function busy_reason()
  local reason = idle.working_reason()
  if reason then return reason end
  if smelt.signal.get("pending_interaction") then return "a dialog is waiting" end
  local work = running_work()
  if work then return work .. " running" end
  if smelt.signal.get("auto_continue_status") then return "a continuation is pending" end
  return unsent_reason()
end

local function away()
  local away_ms = session.requested and REQUESTED_AWAY_MS or AWAY_MS
  return not smelt.signal.get("terminal_focused") or smelt.terminal.idle_ms() >= away_ms
end

-- Restart into the executable on disk after it loads the user's config, unless
-- `blocker` returns a reason not to. Returns nil and the reason when it cannot.
-- Yields.
local restarting = false
local function restart(blocker)
  if restarting then return nil, "a restart is in progress" end
  restarting = true
  local checked, err = executable.run("config", { "check", table.unpack(smelt.cli.config_args()) })
  restarting = false
  if not checked then return nil, "checking your config with the installed version failed: " .. err end
  -- The check yielded; the session may have started work meanwhile.
  local reason = blocker()
  if reason then return nil, reason end
  local ok, restart_err = pcall(smelt.restart)
  if not ok then return nil, tostring(restart_err) end
  return true
end

local follow

-- Restart if nothing blocks it.
local function try_restart()
  if restarting or busy_reason() then return end
  smelt.spawn(function()
    local ok, err = restart(busy_reason)
    if ok or err == nil or not wanted() or busy_reason() then return end
    -- A config or session that cannot restart stays put until the next
    -- version or `/restart`, and says so once.
    session.requested, session.skipped = nil, target
    smelt.log.warn("restart.blocked", { target = target, error = err })
    smelt.notify.warn((target and target .. " installed, but this session cannot restart into it: "
      or "cannot restart: ") .. err, "restart")
    follow()
  end)
end

-- Polls while this session waits to restart. Tells the listener when what it
-- waits for changed.
local poll, poll_ms, shown
function follow()
  local ms = wanted() and (session.requested and REQUESTED_POLL_MS or POLL_MS) or nil
  if ms ~= poll_ms then
    if poll then poll:remove() end
    poll, poll_ms = nil, ms
    poll = ms and smelt.timer.every(ms, function()
      follow()
      if wanted() and away() then try_restart() end
    end)
  end
  local pending = M.pending()
  if pending == shown then return end
  shown = pending
  listener()
end

--- Report the installed version when it is not the running one, or nil, and
--- whether to restart into it without being asked.
---@param version string?
---@param without_asking boolean
function M.follow(version, without_asking)
  target, automatic = version, version ~= nil and without_asking
  follow()
end

--- Call `fn` whenever `M.pending()` changes.
---@param fn fun()
function M.on_change(fn) listener = fn end

--- What this session does once it can, such as "restarts after 1 command", or
--- nil.
---@return string?
function M.pending()
  if not wanted() then return nil end
  local work = running_work()
  return work and "restarts after " .. work or "restarts when idle"
end

--- What this session waits for before it restarts, or nil.
---@return string?
function M.waiting()
  if not wanted() then return nil end
  local reason = busy_reason()
  if reason then return "waiting, " .. reason end
  return away() and "now" or "when you leave the terminal"
end

local function request()
  session.requested, session.skipped = true, nil
  follow()
  try_restart()
end

-- `/restart all` writes a new value, which every session sees, this one too.
local shared = smelt.state.persistent("restart")
shared:on_change("requested_at_ms", request)

local actions = {}

actions[""] = function()
  request()
  local reason = busy_reason()
  if not reason then return end
  local parts = { "restarts when idle", reason }
  if not unsent_reason() then parts[#parts + 1] = "/restart now to stop it" end
  smelt.notify.info(table.concat(parts, " " .. glyphs.sep .. " "), "restart")
end

function actions.now()
  local reason = unsent_reason()
  if reason then return smelt.notify.warn("cannot restart while " .. reason, "restart") end
  smelt.spawn(function()
    local ok, err = restart(unsent_reason)
    if not ok then smelt.notify.warn("cannot restart: " .. err, "restart") end
  end)
end

function actions.all()
  local ok, err = pcall(shared.set, shared, "requested_at_ms", smelt.time.now_ms())
  if not ok then return smelt.notify.error("cannot reach the other sessions: " .. tostring(err), "restart") end
  smelt.notify.info("every session restarts once idle", "restart")
end

function actions.cancel()
  if not wanted() then return smelt.notify.info("no restart is waiting", "restart") end
  session.requested, session.skipped = nil, target
  follow()
  smelt.notify.info("restart cancelled", "restart")
end

smelt.cmd.register("restart", function(ctx)
  local action = actions[ctx.args[1] or ""]
  if not action then return smelt.notify.warn("usage: /restart [now|all|cancel]", "restart") end
  action()
end, {
  description = "restart into the installed smelt and resume this session",
  args = { "now", "all", "cancel" },
})

follow()

return M
