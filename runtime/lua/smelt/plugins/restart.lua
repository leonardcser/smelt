-- Restart plugin: replaces smelt with the version installed on disk and resumes the session.
--
-- A restart keeps the unsent prompt, the stash and queued messages, and runs
-- servers and other commands the agent left running again. One the user asks
-- for goes on with a running turn. One that follows a version the upgrade
-- plugin reports waits until smelt is idle. Either way it waits for commands
-- and agents, and until the user has left the terminal (unfocused, or no input
-- for a while).
--
-- Commands:
--   /restart         restart, and go on with the running turn
--   /restart now     stop what runs and restart
--   /restart all     the same as /restart in every open session
--   /restart cancel  stop waiting to restart
--
-- The session decides, and a UI of another process that shows it follows into
-- the new version.

-- What the restart waits for: `{ pending, waiting }`, or false.
smelt.signal.new("restart", false, { home = "session" })

if not smelt.frontend.runs_session() then
  local function get(field)
    local state = smelt.signal.get("restart")
    return state and state[field] or nil
  end
  return {
    follow = function() end,
    on_change = function(fn) smelt.signal.on("restart", fn) end,
    pending = function() return get("pending") end,
    waiting = function() return get("waiting") end,
  }
end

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
  local unsaved = __smelt_internal.prompt.unsaved_reason()
  if unsaved then return unsaved .. " would be lost" end
end

-- Why this session cannot restart now, or nil.
local function busy_reason()
  local continues = session.requested and smelt.engine.state().turn_active
  local reason = not continues and idle.working_reason()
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

local follow

-- Restart into the executable on disk after it loads the user's config, unless
-- `blocker` returns a reason not to. Returns nil and the reason when it cannot.
-- Yields.
local restarting = false
-- The restart that waits for the running turn to reach its next request.
local underway
local function restart(blocker, opts)
  if restarting then return nil, "a restart is in progress" end
  restarting = true
  local checked, err = executable.run("config", { "check", table.unpack(smelt.cli.config_args()) })
  restarting = false
  if not checked then return nil, "checking your config with the installed version failed: " .. err end
  -- The check yielded; the session may have started work meanwhile.
  local reason = blocker()
  if reason then return nil, reason end
  local ok, result = pcall(smelt.restart, opts)
  if not ok then return nil, tostring(result) end
  underway = result
  follow()
  return true
end

-- Restart if nothing blocks it.
local function try_restart()
  if restarting or underway or busy_reason() then return end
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

local function publish()
  -- `ready` publishes what the config decided.
  if smelt.phase() ~= "running" then return end
  local shown = smelt.signal.get("restart") or {}
  local pending = M.pending()
  local waiting = M.waiting()
  if shown.pending == pending and shown.waiting == waiting then return end
  smelt.signal.set("restart", pending and { pending = pending, waiting = waiting } or false)
end

-- Polls while this session waits to restart.
local poll, poll_ms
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
  publish()
end

--- Report the installed version when it is not the running one, or nil, and
--- whether to restart into it without being asked.
---@param version string?
---@param without_asking boolean
function M.follow(version, without_asking)
  target, automatic = version, version ~= nil and without_asking
  follow()
end

--- Call `fn` whenever `M.pending()` or `M.waiting()` changes.
---@param fn fun()
function M.on_change(fn) smelt.signal.on("restart", fn) end

--- What this session does once it can, such as "restarts after 1 command", or
--- nil.
---@return string?
function M.pending()
  if not wanted() then return nil end
  local work = running_work()
  if work then return "restarts after " .. work end
  return session.requested and "restarts soon" or "restarts when idle"
end

--- What this session waits for before it restarts, or nil.
---@return string?
function M.waiting()
  if not wanted() then return nil end
  local reason = busy_reason()
  if reason then return "waiting, " .. reason end
  if underway then return "before the next model request" end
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
  if not reason then
    if smelt.engine.state().turn_active then
      smelt.notify.info("restarts before the next model request, then goes on with the turn", "restart")
    end
    return
  end
  local parts = { "restarts soon", reason }
  if not unsent_reason() then parts[#parts + 1] = "/restart now to stop it" end
  smelt.notify.info(table.concat(parts, " " .. glyphs.sep .. " "), "restart")
end

function actions.now()
  local reason = unsent_reason()
  if reason then return smelt.notify.warn("cannot restart while " .. reason, "restart") end
  smelt.spawn(function()
    local ok, err = restart(unsent_reason, { now = true })
    if not ok then smelt.notify.warn("cannot restart: " .. err, "restart") end
  end)
end

function actions.all()
  local ok, err = pcall(shared.set, shared, "requested_at_ms", smelt.time.now_ms())
  if not ok then return smelt.notify.error("cannot reach the other sessions: " .. tostring(err), "restart") end
  smelt.notify.info("every session restarts soon", "restart")
end

function actions.cancel()
  if not wanted() then return smelt.notify.info("no restart is waiting", "restart") end
  session.requested, session.skipped = nil, target
  if underway then underway:remove() end
  underway = nil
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
  home = "session",
})

follow()
smelt.events.on("ready", publish)

return M
