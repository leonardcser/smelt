-- Upgrade plugin: when to run `smelt upgrade`, and what to show.
--
-- The `smelt upgrade` CLI checks GitHub, downloads, verifies and swaps the
-- binary. This plugin runs it in the background at startup and every hour, and
-- shows the outcome on the startup banner's version row, after the running
-- version:
--   * "→ vX · /upgrade" when an update is available
--   * "→ vX · downloading 56%" while an installation runs
--   * "→ vX · /restart" once installed
--   * "→ vX · restarts when idle" or "restarts after 1 command" once
--     installed, with `autoupgrade = "auto"`, or after `/restart`
--   * "· upgrade failed · /upgrade status"
--   * "· updated from vX · /changelog" on the first launch after a version change
--
-- With `autoupgrade = "install"` or `"auto"` (the default), updates the CLI
-- marks as safe install without asking. Automatic installs stay quiet; failure
-- details remain in shared status, and `/upgrade` can retry them.
--
-- An installation tells every session that uses it through the shared status
-- file, and any other way to replace the executable, such as `cargo install`,
-- through the file itself. With `"install"` a session keeps its version until
-- it restarts. With `"auto"` it restarts into a newer installed version by
-- itself once nothing runs or waits and the user has left the terminal
-- (unfocused, or no input for a while).
--
-- A restart resumes the session. It keeps the unsent prompt and the stash, and
-- runs servers and other commands the agent left running again.
--
-- Commands:
--   /upgrade         start or follow an installation
--   /upgrade check   check now and report the result
--   /upgrade status  live status shared by sessions using this installation
--   /restart         restart into the installed version once nothing runs
--   /restart now     stop what runs and restart
--   /restart all     the same as /restart in every open session
--   /restart cancel  stop waiting to restart
--   /changelog      release notes of recent releases

local REQUEST_TIMEOUT_MS = 60000
-- How long without input counts as away while the terminal keeps focus.
local RESTART_AWAY_MS = 10 * 60 * 1000
local RESTART_POLL_MS = 15 * 1000
-- The same for a restart the user asked for. It only avoids cutting off a
-- word they are typing.
local REQUESTED_AWAY_MS = 3 * 1000
local REQUESTED_POLL_MS = 2 * 1000

local idle = require("smelt.idle")
local glyphs = require("smelt.chrome.glyphs")
local rows = require("smelt.widgets.rows")
local hints = require("smelt.chrome.hints")

-- Per-process state that survives /reload.
local session = smelt.state.get("upgrade")
-- Captured once at startup: after an upgrade replaces the file, the OS may
-- report the running image under another name.
if session.exe == nil then session.exe = smelt.os.exe_path() or false end
session.next_check_ms = session.next_check_ms or 0
-- The newest `/restart all` this session has seen. Those sent before it
-- started do not concern it.
session.restart_seen_ms = session.restart_seen_ms or smelt.time.now_ms()

local function mode()
  local m = smelt.settings.autoupgrade
  if m == "off" or m == "notify" or m == "install" or m == "auto" then return m end
  return "auto"
end

local function installs()
  return mode() == "install" or mode() == "auto"
end

local function channel()
  return smelt.settings.autoupgrade_channel == "unstable" and "unstable" or "stable"
end

-- ── first launch after an update ──────────────────────────────────────

-- The version that ran last. It differs from this one on the first launch after
-- an update or downgrade. Source builds neither read nor record it.
local seen = smelt.state.persistent("last_version")

if session.updated_from == nil then
  local previous = smelt.build.release and seen:get("version")
  session.updated_from = previous ~= smelt.build.version and previous or false
end

smelt.events.on("ready", function()
  if smelt.build.release then seen:set("version", smelt.build.version) end
end)

-- ── checks and installs ───────────────────────────────────────────────

-- The CLI ends its stderr with one `error:` line that names the cause.
local function cli_error(result)
  local last
  for line in ("\n" .. (result.stderr or "")):gmatch("\nerror: ([^\r\n]+)") do last = line end
  return last or ("exit status " .. tostring(result.exit_code))
end

-- Run `smelt upgrade [args] --json`. Returns the report, or nil and a one-line
-- error.
local function run_cli(args)
  if not session.exe then return nil, "cannot locate the smelt executable" end
  local argv = { "upgrade" }
  for _, arg in ipairs(args) do argv[#argv + 1] = arg end
  for _, arg in ipairs({ "--json", "--channel", channel() }) do argv[#argv + 1] = arg end
  local result, err = smelt.process.run(session.exe, argv, { timeout_ms = REQUEST_TIMEOUT_MS })
  if not result then return nil, err or "failed to run smelt upgrade" end
  if result.timed_out then return nil, "smelt upgrade timed out" end
  if result.exit_code ~= 0 then
    smelt.log.warn("upgrade.failed", {
      args = argv, exit_code = result.exit_code, stderr = result.stderr,
    })
    return nil, cli_error(result)
  end
  local reply = smelt.json.decode(result.stdout or "")
  if type(reply) ~= "table" or type(reply.current) ~= "string"
      or (reply.status ~= nil and type(reply.status) ~= "table")
      or (args[1] == "check" and (type(reply.latest) ~= "string" or type(reply.update) ~= "boolean")) then
    return nil, "unexpected output from smelt upgrade"
  end
  return reply
end

local stages = {
  starting = "starting", checking = "checking for updates", downloading = "downloading",
  available = "update available, run /upgrade to install",
  verifying = "verifying checksum", extracting = "extracting", validating = "validating executable",
  installing = "installing", building = "building", installed = "installed, run /restart to use it",
  up_to_date = "up to date", failed = "failed", interrupted = "interrupted, run /upgrade to retry",
}

local function download_text(status)
  local bytes, total = status.downloaded_bytes or 0, status.total_bytes
  local text = string.format("%.1f MiB", bytes / 1048576)
  if total and total > 0 then
    text = text .. string.format(" / %.1f MiB (%d%%)", total / 1048576,
      math.min(100, math.floor(bytes * 100 / total)))
  end
  return text
end

local function status_text(status)
  local text = (status.target or "smelt") .. " (" .. (status.channel or "unknown channel") .. "): "
    .. (stages[status.stage] or status.stage or "unknown")
  if status.stage == "downloading" then text = text .. " " .. download_text(status) end
  if status.activity then text = text .. ": " .. status.activity end
  if status.error then text = text .. ": " .. status.error end
  return text
end

-- Short progress for the banner: "downloading 56%".
local function progress_text(status)
  local text = (stages[status.stage] or status.stage or "upgrading"):match("^[^,]+")
  local total = status.total_bytes
  if status.stage == "downloading" and total and total > 0 then
    text = text .. string.format(" %d%%", math.min(100, math.floor((status.downloaded_bytes or 0) * 100 / total)))
  end
  return text
end

-- The version installed where this session's executable lives, when it is not
-- the one running.
local function installed_version()
  local snapshot, check = session.snapshot, session.check
  if snapshot and snapshot.status and snapshot.status.running then return nil end
  local current = check and check.current or snapshot and snapshot.current
  if current and current ~= "" and current ~= smelt.build.display then return current end
end

-- Major, minor, patch, and commits since that release: "v0.6.3-12-abc1234".
local function version_parts(version)
  local major, minor, patch, commits = version:match("^v?(%d+)%.(%d+)%.(%d+)%-?(%d*)")
  if not major then return nil end
  return { tonumber(major), tonumber(minor), tonumber(patch), tonumber(commits) or 0 }
end

-- Whether `version` is older than the running one. It may not read what this
-- session saved, so only the user moves a session to it.
local function is_older(version)
  local theirs, ours = version_parts(version), version_parts(smelt.build.display)
  if not theirs or not ours then return false end
  for i = 1, #ours do
    if theirs[i] ~= ours[i] then return theirs[i] < ours[i] end
  end
  return false
end

-- Whether this session restarts once it can: the user asked, or `autoupgrade`
-- follows an installation.
local function wants_restart()
  if session.restart_requested then return true end
  local target = installed_version()
  return mode() == "auto" and target ~= nil and not is_older(target)
    and session.restart_blocked ~= target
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

-- "→ target  rest" on the banner's version row, the target in green.
local function toward(target, rest)
  local muted = { fg = "Comment" }
  return {
    { text = "→ ", style = muted },
    { text = target, style = { fg = "SmeltSuccess" } },
    { text = "  " .. rest, style = muted },
  }
end

-- What follows the running version on the banner's version row: "→ target"
-- when a newer version is known, then what happened or the command to run.
local function banner_text()
  local snapshot, check = session.snapshot, session.check
  local status = snapshot and snapshot.status
  local target = installed_version()
  if status and status.running then
    if status.target then return toward(status.target, progress_text(status)) end
    return "· " .. progress_text(status)
  elseif wants_restart() then
    local work = running_work()
    local rest = work and "restarts after " .. work or "restarts when idle"
    return target and toward(target, rest) or "· " .. rest
  elseif target then
    return toward(target, "/restart")
  elseif status and (status.stage == "failed" or status.stage == "interrupted") then
    return "· upgrade " .. status.stage .. " · /upgrade status"
  elseif check and check.update then
    return toward(check.latest, "/upgrade")
  elseif not check and status and status.stage == "available" and status.target then
    return toward(status.target, "/upgrade")
  elseif session.updated_from then
    return "· updated from v" .. session.updated_from .. " · /changelog"
  end
end

local declare = smelt.ui.declare
local UPGRADE, CHANGELOG = declare("upgrade"), declare("changelog")
smelt.banner.source("upgrade", function()
  local suffix = banner_text()
  return suffix and { suffix = suffix }
end)

-- The open `/upgrade status` view: `{ status, err, refresh }`.
local status_view
-- Timer control, defined with the timers below.
local follow_progress, schedule_check, follow_restart
-- Status view rendering, defined with the /upgrade command.
local next_action, status_lines

local function update_view(status, err)
  if not status_view then return end
  status_view.status, status_view.err, status_view.loaded = status, err, true
  status_view.refresh()
  hints.refresh()
end

local function notify_result(snapshot)
  local status = snapshot.status
  local text = status_text(status)
  if status.stage == "up_to_date" then
    text = snapshot.current == smelt.build.display and ("smelt is up to date (" .. snapshot.current .. ")")
      or (snapshot.current .. " installed, run /restart to use it")
  end
  if status.stage == "failed" then smelt.notify.error(text, "upgrade")
  elseif status.stage == "interrupted" then smelt.notify.warn(text, "upgrade")
  else smelt.notify.info(text, "upgrade") end
end

local function apply_shared(snapshot, observe)
  local previous_banner = banner_text()
  local notified = false
  session.snapshot = snapshot
  if session.check and session.check.current ~= snapshot.current then session.check = nil end
  local status = snapshot.status
  if status and status.running then
    if observe then session.observed = status.operation_id end
  else
    if status and session.observed and session.observed == status.operation_id then
      notify_result(snapshot)
      notified = true
    end
    session.observed = nil
  end
  if previous_banner ~= banner_text() then smelt.banner.refresh() end
  update_view(status)
  follow_progress()
  follow_restart()
  return notified
end

local function apply_check(report, verbose)
  local previous_banner = banner_text()
  session.check = report
  if report.update then
    local key = report.channel .. ":" .. report.latest
    if verbose or (mode() == "notify" and session.announced ~= key) then
      session.announced = key
      smelt.notify.info("update " .. report.latest .. " available, run /upgrade", "upgrade")
    end
  elseif verbose then
    smelt.notify.info(report.current == smelt.build.display and ("smelt is up to date (" .. report.current .. ")")
      or (report.current .. " installed, run /restart to use it"), "upgrade")
  end
  if previous_banner ~= banner_text() then smelt.banner.refresh() end
  follow_restart()
end

-- Serialize CLI requests, but keep the latest explicit command when a quiet
-- poll is in flight. Operation liveness always comes from the next snapshot.
-- `stale` means the installation changed after the request in flight started.
local busy, pending, stale = false, nil, false
-- The timer that polls a running installation.
local progress
local function request(action, verbose)
  if busy then
    if verbose then pending = action end
    return
  end
  busy = true
  smelt.spawn(function()
    local ok, err = pcall(function()
      local args = action == "status" and { "status" } or { "--background" }
      if action == "auto" then
        args = { "--background", "--policy", "auto" }
      end
      local snapshot, read_err = run_cli(args)
      if not snapshot then
        session.next_check_ms = smelt.time.now_ms() + __smelt_internal.__check_delay_ms(true)
        schedule_check()
        update_view(nil, read_err)
        if verbose then smelt.notify.warn("upgrade request failed: " .. read_err, "upgrade") end
        return
      end
      local notified = apply_shared(snapshot, verbose)
      if verbose and not notified and action ~= "status" and snapshot.status then
        if snapshot.status.running then
          smelt.notify.info(status_text(snapshot.status) .. "; run /upgrade status for progress", "upgrade")
        else
          notify_result(snapshot)
        end
      end
    end)
    busy = false
    if not ok then error(err, 0) end
    if pending then
      local action = pending
      pending, stale = nil, false
      request(action, true)
    elseif stale then
      stale = false
      request("status", false)
    end
  end)
end

local function installation_changed()
  if progress then return end
  if busy then stale = true else request("status", false) end
end

-- Manual checks bypass the shared hourly cache.
local checking, check_verbose = false, false
local function check_updates(automatic, verbose)
  check_verbose = check_verbose or verbose
  if checking then return end
  checking = true
  smelt.spawn(function()
    local ok, err = pcall(function()
      local report, check_err = run_cli(verbose and { "check" } or { "check", "--policy", "auto" })
      if not report then
        session.next_check_ms = smelt.time.now_ms() + __smelt_internal.__check_delay_ms(true)
        if check_verbose then smelt.notify.warn("upgrade check failed: " .. check_err, "upgrade") end
        return
      end
      -- The channel changed while this check ran; the next check follows it.
      if report.channel ~= channel() then return end
      session.next_check_ms = smelt.time.now_ms() + __smelt_internal.__check_delay_ms(false)
      apply_check(report, check_verbose)
      if automatic and installs() and report.update and report.auto_install == true then
        request("auto", false)
      end
    end)
    checking, check_verbose = false, false
    schedule_check()
    if not ok then error(err, 0) end
  end)
end

-- Polls shared status every second only while an installation runs or the
-- status view is open: lock release, which ends an installation, writes no file.
local function wants_progress()
  local status = session.snapshot and session.snapshot.status
  return (status and status.running) or status_view ~= nil
end

function follow_progress()
  local wanted = wants_progress()
  if wanted and not progress then
    progress = smelt.timer.every(1000, function()
      if wants_progress() then request("status", false) end
    end)
  elseif not wanted and progress then
    progress:remove()
    progress = nil
  end
end

-- One timer per pending check, so an idle session sleeps until it is due.
local next_check
function schedule_check()
  if next_check then next_check:remove() end
  next_check = nil
  if mode() == "off" then return end
  local delay = math.max(0, session.next_check_ms - smelt.time.now_ms())
  next_check = smelt.timer.after(delay, function()
    next_check = nil
    if mode() == "off" or checking then return end
    check_updates(installs(), false)
  end)
end

smelt.signal.on("settings_autoupgrade", function()
  schedule_check()
  follow_restart()
  smelt.banner.refresh()
end)

-- A channel switch drops the other channel's result and checks again now.
smelt.signal.on("settings_autoupgrade_channel", function()
  if session.check and session.check.channel == channel() then return end
  local previous_banner = banner_text()
  session.check = nil
  session.next_check_ms = 0
  if previous_banner ~= banner_text() then smelt.banner.refresh() end
  schedule_check()
end)

local function watch(dir, name, on_change)
  local ok, err = pcall(smelt.fs.watch, dir, on_change, { recursive = false, name = name })
  if not ok then
    smelt.log.warn("upgrade.watch_failed", { dir = dir, name = name, error = tostring(err) })
  end
end

-- `smelt upgrade` runs elsewhere (another session, a shell) announce
-- themselves by writing the shared status file. Other installers, such as
-- `cargo install`, only replace the executable.
if session.exe then
  local dir, file = session.exe:match("^(.*)[/\\]([^/\\]+)$")
  dir, file = dir or ".", file or session.exe
  watch(dir, ".smelt-upgrade.status.json", installation_changed)
  watch(dir, file, installation_changed)
end

-- Without the installation lock no upgrade has run here, and the CLI would
-- report no status, so the startup read is skipped.
local function upgrade_recorded()
  local dir = session.exe and session.exe:match("^(.*)[/\\]")
  return dir ~= nil and smelt.fs.stat(dir .. "/.smelt-upgrade.lock") ~= nil
end

-- ── restart into an installed upgrade ─────────────────────────────────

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
  local away_ms = session.restart_requested and REQUESTED_AWAY_MS or RESTART_AWAY_MS
  return not smelt.signal.get("terminal_focused") or smelt.terminal.idle_ms() >= away_ms
end

-- Restart into the executable on disk after it loads the user's config, unless
-- `blocker` returns a reason not to. Returns nil and the reason when it cannot.
-- Yields.
local restarting = false
local function restart(blocker)
  if restarting then return nil, "a restart is in progress" end
  if not session.exe then return nil, "cannot locate the smelt executable" end
  restarting = true
  local args = { "config", "check" }
  for _, arg in ipairs(smelt.cli.config_args()) do args[#args + 1] = arg end
  local result, err = smelt.process.run(session.exe, args, { timeout_ms = REQUEST_TIMEOUT_MS })
  restarting = false
  if not result then return nil, err or "failed to run smelt" end
  if result.timed_out then return nil, "checking the config timed out" end
  if result.exit_code ~= 0 then
    return nil, "the installed version cannot load your config: " .. cli_error(result)
  end
  -- The check yielded; the session may have started work meanwhile.
  local reason = blocker()
  if reason then return nil, reason end
  local ok, restart_err = pcall(smelt.restart)
  if not ok then return nil, tostring(restart_err) end
  return true
end

-- What the banner last said this session waits for.
local shown_work
local function refresh_restart()
  shown_work = wants_restart() and running_work() or nil
  smelt.banner.refresh()
  if status_view then status_view.refresh() end
  follow_restart()
end

-- Restart if nothing blocks it.
local function try_restart()
  if restarting or busy_reason() then return end
  smelt.spawn(function()
    local ok, err = restart(busy_reason)
    if ok or err == nil or not wants_restart() or busy_reason() then return end
    -- A config or session that cannot restart stays put until the next
    -- version or `/restart`, and says so once.
    local target = installed_version()
    session.restart_requested, session.restart_blocked = nil, target
    smelt.log.warn("upgrade.restart_blocked", { target = target, error = err })
    smelt.notify.warn((target and target .. " installed, but this session cannot restart into it: "
      or "cannot restart: ") .. err, "upgrade")
    refresh_restart()
  end)
end

-- Polls while this session waits to restart.
local restart_poll, restart_poll_ms
function follow_restart()
  local wanted = wants_restart() and (session.restart_requested and REQUESTED_POLL_MS or RESTART_POLL_MS) or nil
  if wanted == restart_poll_ms then return end
  if restart_poll then restart_poll:remove() end
  restart_poll, restart_poll_ms = nil, wanted
  if not wanted then return end
  restart_poll = smelt.timer.every(wanted, function()
    if not wants_restart() then return follow_restart() end
    if running_work() ~= shown_work then refresh_restart() end
    if away() then try_restart() end
  end)
end

local function request_restart()
  session.restart_requested, session.restart_blocked = true, nil
  refresh_restart()
  try_restart()
end

-- `/restart all` leaves the time of the request in a store whose file every
-- session watches.
local ALL_REQUEST = "restart"
local all_request = smelt.state.persistent(ALL_REQUEST)
local function follow_all_request()
  local at = all_request:get("requested_at_ms")
  if type(at) ~= "number" or at <= session.restart_seen_ms then return end
  session.restart_seen_ms = at
  request_restart()
end

local function request_restart_all()
  local now = smelt.time.now_ms()
  local ok, err = pcall(all_request.set, all_request, "requested_at_ms", now)
  if not ok then return smelt.notify.error("cannot reach the other sessions: " .. tostring(err), "upgrade") end
  session.restart_seen_ms = now
  request_restart()
  smelt.notify.info("every session restarts once idle", "upgrade")
end

local function cancel_restart()
  if not wants_restart() then return smelt.notify.info("no restart is waiting", "upgrade") end
  session.restart_requested, session.restart_blocked = nil, installed_version()
  refresh_restart()
  smelt.notify.info("restart cancelled", "upgrade")
end

smelt.events.on("ready", function()
  local dir = smelt.path.state_dir() .. "/plugins"
  local ok, err = smelt.fs.mkdir(dir)
  if not ok then return smelt.log.warn("upgrade.watch_failed", { dir = dir, error = err }) end
  watch(dir, ALL_REQUEST .. ".json", follow_all_request)
  follow_all_request()
end)

if session.snapshot == nil and upgrade_recorded() then request("status", false) end
follow_progress()
follow_restart()
schedule_check()

-- ── /upgrade status ───────────────────────────────────────────────────

-- Status kind and the word for each stage.
local STAGE_VIEW = {
  starting = { "running", "starting" }, checking = { "running", "checking" },
  downloading = { "running", "downloading" }, verifying = { "running", "verifying" },
  extracting = { "running", "extracting" }, validating = { "running", "validating" },
  installing = { "running", "installing" }, building = { "running", "building" },
  available = { "waiting", "update available" }, installed = { "ok", "installed" },
  up_to_date = { "ok", "up to date" }, failed = { "failed", "failed" },
  interrupted = { "failed", "interrupted" },
}

-- What Enter does in the status view, or nil while an installation runs.
function next_action(status)
  if installed_version() then return "restart" end
  if not status then return "upgrade" end
  if status.running then return nil end
  if status.stage == "installed" then return nil end
  if status.stage == "available" then return "install" end
  if status.stage == "failed" or status.stage == "interrupted" then return "retry" end
  return "check"
end

-- What this session waits for before it restarts, or nil.
local function restart_text()
  if not wants_restart() then return nil end
  local reason = busy_reason()
  if reason then return "waiting, " .. reason end
  return away() and "now" or "when you leave the terminal"
end

local function mib(bytes) return string.format("%.1f", (bytes or 0) / 1048576) end

function status_lines(view, width)
  local status = view.status
  local lines = {}
  rows.add(lines, rows.kv(width, "running", smelt.build.display ~= "" and smelt.build.display or ("v" .. smelt.build.version)))
  local installed, restarts = installed_version(), restart_text()
  if installed then rows.add(lines, rows.kv(width, "installed", installed)) end
  if restarts then rows.add(lines, rows.kv(width, "restart", restarts)) end
  if view.err then
    lines[#lines + 1] = rows.blank()
    lines[#lines + 1] = { { text = glyphs.err .. " ", style = { fg = "ErrorMsg" } }, { text = "status unavailable", style = { fg = "ErrorMsg" } } }
    rows.add(lines, rows.kv(width, "", view.err, { style = { fg = "ErrorMsg" } }))
    return lines
  end
  if not status then
    lines[#lines + 1] = rows.blank()
    rows.add(lines, rows.empty(view.loaded and "no upgrades yet" or ("reading status" .. glyphs.ell)))
    return lines
  end
  if status.target and status.target ~= installed then
    rows.add(lines, rows.kv(width, "target", status.target))
  end
  local entry = STAGE_VIEW[status.stage] or { "stopped", tostring(status.stage or "unknown") }
  local glyph, gstyle = glyphs.status(entry[1])
  rows.add(lines, rows.kv(width, "status", {
    { text = glyph .. " ", style = gstyle },
    { text = entry[2], style = entry[1] == "failed" and { fg = "ErrorMsg" } or nil },
  }))
  local total = status.total_bytes
  if status.stage == "downloading" and total and total > 0 then
    local ratio = math.min(1, (status.downloaded_bytes or 0) / total)
    local value = string.format("%d%%", math.floor(ratio * 100))
    local size = mib(status.downloaded_bytes) .. " / " .. mib(total) .. " MiB"
    local bar_w = math.max(4, math.min(32, width - rows.LABEL - 2 - 2 - #value - 2 - #size))
    local line = { { text = rows.fit("progress", rows.LABEL) .. "  ", style = rows.MUTED } }
    rows.add(line, rows.meter(ratio, bar_w, { fill = { fg = false } }))
    line[#line + 1] = { text = "  " .. value }
    if width - rows.LABEL - 2 - bar_w - 2 - #value >= #size + 2 then line[#line + 1] = { text = "  " .. size, style = rows.MUTED } end
    lines[#lines + 1] = line
  end
  if status.activity then rows.add(lines, rows.kv(width, "activity", status.activity)) end
  local finished = status.stage == "installed" or status.stage == "failed" or status.stage == "interrupted"
  if status.started_at_ms and (status.running or finished) then
    local ended = status.running and smelt.time.now_ms() or (status.updated_at_ms or smelt.time.now_ms())
    rows.add(lines, rows.kv(width, "elapsed", smelt.text.format_duration(math.max(0, ended - status.started_at_ms))))
  end
  if status.error then rows.add(lines, rows.kv(width, "error", status.error, { style = { fg = "ErrorMsg" } })) end
  return lines
end

local restart_actions = { all = request_restart_all, cancel = cancel_restart }

restart_actions[""] = function()
  request_restart()
  local reason = busy_reason()
  if not reason then return end
  local parts = { "restarts when idle", reason }
  if not unsent_reason() then parts[#parts + 1] = "/restart now to stop it" end
  smelt.notify.info(table.concat(parts, " " .. glyphs.sep .. " "), "upgrade")
end

function restart_actions.now()
  local reason = unsent_reason()
  if reason then return smelt.notify.warn("cannot restart while " .. reason, "upgrade") end
  smelt.spawn(function()
    local ok, err = restart(unsent_reason)
    if not ok then smelt.notify.warn("cannot restart: " .. err, "upgrade") end
  end)
end

smelt.cmd.register("restart", function(args)
  local action = restart_actions[smelt.text.trim(args or "")]
  if not action then return smelt.notify.warn("usage: /restart [now|all|cancel]", "upgrade") end
  action()
end, {
  desc = "restart into the installed smelt and resume this session",
  args = { "now", "all", "cancel" },
})

smelt.cmd.register("upgrade", function(args)
  local action = smelt.text.trim(args or "")
  if action == "status" then
    if not status_view then
      local view = { refresh = function() end }
      local win, refresh = rows.body(function(width) return status_lines(view, width) end)
      view.refresh = refresh
      status_view = view
      smelt.dialog.new({
        name = UPGRADE,
        kind = "view",
        height = "fit",
        title = "upgrade",
        context = function() return (view.status and view.status.channel) or channel() end,
        hints = function()
          local next_step = next_action(view.status)
          local out = {}
          if next_step then out[1] = { "enter", next_step } end
          out[#out + 1] = { "f1", "keys" }
          return out
        end,
        panels = { { win, height = "fit" } },
        focus = win,
        scope = "dialog.view",
        on_submit = function(dialog)
          local next_step = next_action(view.status)
          if next_step == "restart" then
            dialog:close()
            smelt.cmd.run("/restart")
          elseif next_step then
            request("start", true)
          end
        end,
        on_close = function()
          if status_view == view then status_view = nil end
          follow_progress()
        end,
      })
      follow_progress()
    end
    request("status", true)
    return
  end
  if action ~= "" and action ~= "check" then
    smelt.notify.warn("usage: /upgrade [check|status]", "upgrade")
    return
  end
  if action == "check" then check_updates(false, true) else request("start", true) end
end, { desc = "start or follow an upgrade", args = { "check", "status" } })

-- ── /changelog ────────────────────────────────────────────────────────

smelt.keymap.scope("changelog", {
  desc = "Changelog",
  extends = "dialog.view",
  actions = { upgrade = "Install the newest release" },
  keys = { { "n", "u", "upgrade" } },
})

local function release_notes(list)
  local sections = {}
  for _, item in ipairs(list) do
    local heading = "# v" .. item.version .. " " .. glyphs.sep .. " " .. item.date
    if item.running then heading = heading .. " " .. glyphs.sep .. " running"
    elseif item.new then heading = heading .. " " .. glyphs.sep .. " new" end
    sections[#sections + 1] = heading .. "\n\n" .. item.notes
  end
  return table.concat(sections, "\n\n")
end

local function update_known()
  local check = session.check
  if check and check.update then return check.latest end
  local status = session.snapshot and session.snapshot.status
  if status and status.stage == "available" then return status.target end
end

-- Reopening the dialog while a refresh is in flight shares the same request.
local changelog_buf, refreshing
smelt.cmd.register("changelog", function()
  local buf = smelt.buf.new({ mode = "markdown", readonly = true })
  buf:set_source(session.notes or "_Loading release notes..._")
  local text = smelt.ui.text({ buf = buf, interactive = true })
  text:configure({ hide_cursor = true })
  changelog_buf = buf
  local running = smelt.build.display ~= "" and smelt.build.display or ("v" .. smelt.build.version)
  smelt.dialog.new({
    name = CHANGELOG,
    kind = "view", placement = "page",
    title = "changelog",
    context = "running " .. running,
    hints = function()
      if update_known() then return { { action = "upgrade" }, { "f1", "keys" } } end
      return { { "f1", "keys" } }
    end,
    panels = { { text, height = "fill" } },
    focus = text,
    scope = "changelog",
    actions = {
      upgrade = function(dialog)
        if not update_known() then return false end
        dialog:close()
        smelt.cmd.run("/upgrade")
      end,
    },
    on_close = function() if changelog_buf == buf then changelog_buf = nil end end,
  })
  if refreshing then return end
  refreshing = true
  smelt.spawn(function()
    local function show(refresh)
      local reply = smelt.task.external(function(id) __smelt_internal.__release_notes(id, refresh) end)
      if not reply.releases then return end
      local notes = release_notes(reply.releases)
      if changelog_buf and notes ~= session.notes then changelog_buf:set_source(notes) end
      session.notes = notes
      return reply.refresh
    end
    if show(false) then show(true) end
    refreshing = false
  end)
end, { desc = "show release notes of recent smelt releases" })
