-- Upgrade plugin: when to run `smelt upgrade`, and what to show.
--
-- The `smelt upgrade` CLI checks GitHub, downloads, verifies and swaps the
-- binary. This plugin runs it in the background at startup and every hour, and
-- shows the outcome on the startup banner's version row, after the running
-- version:
--   * "→ vX · /upgrade" when an update is available
--   * "→ vX · downloading 56%" while an installation runs
--   * "→ vX · /restart" once installed
--   * "→ vX · restarts when idle" once installed, with `autoupgrade = "auto"`
--   * "· upgrade failed · /upgrade status"
--   * "· updated from vX · /changelog" on the first launch after a version change
--
-- With `autoupgrade = "install"` or `"auto"` (the default), updates the CLI
-- marks as safe install without asking. Automatic installs stay quiet; failure
-- details remain in shared status, and `/upgrade` can retry them.
--
-- An installation tells every session that uses it through the shared status
-- file. With `"install"` a session keeps its version until it restarts. With
-- `"auto"` it restarts into the installed version by itself once idle, and
-- resumes: nothing runs or waits, the prompt is empty, and the user has left
-- the terminal (unfocused, or no input for a while).
--
-- Commands:
--   /upgrade         start or follow an installation
--   /upgrade check   check now and report the result
--   /upgrade status  live status shared by sessions using this installation
--   /restart        restart into the installed version and resume
--   /changelog      release notes of recent releases

local RELEASES_URL = "https://api.github.com/repos/leonardcser/smelt/releases?per_page=20"
local CHECK_EVERY_MS = 3600 * 1000
local RETRY_MS = 300 * 1000
local REQUEST_TIMEOUT_MS = 60000
-- How long without input counts as away while the terminal keeps focus.
local RESTART_AWAY_MS = 10 * 60 * 1000
local RESTART_POLL_MS = 15 * 1000

local idle = require("smelt.idle")
local glyphs = require("smelt.chrome.glyphs")
local kit = require("smelt.widgets.rows")
local hints = require("smelt.chrome.hints")

-- Per-process state that survives /reload.
local session = smelt.state.get("upgrade")
-- Captured once at startup: after an upgrade replaces the file, the OS may
-- report the running image under another name.
if session.exe == nil then session.exe = smelt.os.exe_path() or false end
session.last_check_ms = session.last_check_ms or 0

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

-- Record the version this launch runs. Returns the previous one when it
-- differs, which happens on the first launch after an update or downgrade.
-- Source builds return nil.
local function previous_version()
  if not smelt.build.release then return nil end
  local seen = smelt.state.persistent("last_version")
  local previous = seen.version
  seen.version = smelt.build.version
  if previous ~= smelt.build.version then return previous end
end

if session.updated_from == nil then session.updated_from = previous_version() or false end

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

-- The version an upgrade installed where this session's executable lives,
-- when it is not the one running. Only installs that `smelt upgrade` finished
-- count: it never installs an older version.
local function installed_upgrade()
  local snapshot = session.snapshot
  local status = snapshot and snapshot.status
  if not status or status.running
      or (status.stage ~= "installed" and status.stage ~= "up_to_date") then
    return nil
  end
  if snapshot.current ~= smelt.build.display then return snapshot.current end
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
  local current = check and check.current or snapshot and snapshot.current
  if status and status.running then
    if status.target then return toward(status.target, progress_text(status)) end
    return "· " .. progress_text(status)
  elseif status and (status.stage == "failed" or status.stage == "interrupted") then
    return "· upgrade " .. status.stage .. " · /upgrade status"
  elseif current and current ~= smelt.build.display then
    if mode() == "auto" and installed_upgrade() == current and session.restart_blocked ~= current then
      return toward(current, "restarts when idle")
    end
    return toward(current, "/restart")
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
end

-- Serialize CLI requests, but keep the latest explicit command when a quiet
-- poll is in flight. Operation liveness always comes from the next snapshot.
local busy, pending = false, nil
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
        session.last_check_ms = smelt.time.now_ms() - CHECK_EVERY_MS + RETRY_MS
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
      pending = nil
      request(action, true)
    end
  end)
end

-- Availability checks are session-local and do not serialize with installers.
local checking, check_verbose = false, false
local function check_updates(automatic, verbose)
  check_verbose = check_verbose or verbose
  if checking then return end
  checking = true
  smelt.spawn(function()
    local ok, err = pcall(function()
      local report, check_err = run_cli({ "check" })
      if not report then
        session.last_check_ms = smelt.time.now_ms() - CHECK_EVERY_MS + RETRY_MS
        if check_verbose then smelt.notify.warn("upgrade check failed: " .. check_err, "upgrade") end
        return
      end
      -- The channel changed while this check ran; the next check follows it.
      if report.channel ~= channel() then return end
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
local progress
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
  local delay = math.max(0, session.last_check_ms + CHECK_EVERY_MS - smelt.time.now_ms())
  next_check = smelt.timer.after(delay, function()
    next_check = nil
    if mode() == "off" or checking then return end
    session.last_check_ms = smelt.time.now_ms()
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
  session.last_check_ms = 0
  if previous_banner ~= banner_text() then smelt.banner.refresh() end
  schedule_check()
end)

-- Installations started elsewhere (another session, `smelt upgrade` in a
-- shell) announce themselves by writing the shared status file.
if session.exe then
  local ok, err = pcall(smelt.fs.watch, session.exe:match("^(.*)[/\\]") or ".", function(event)
    if progress then return end
    for _, path in ipairs(event.paths) do
      if path:match("[/\\]%.smelt%-upgrade%.status%.json$") then
        request("status", false)
        return
      end
    end
  end, { recursive = false })
  if not ok then smelt.log.warn("upgrade.watch_failed", { exe = session.exe, error = tostring(err) }) end
end

-- Without the installation lock no upgrade has run here, and the CLI would
-- report no status, so the startup read is skipped.
local function upgrade_recorded()
  local dir = session.exe and session.exe:match("^(.*)[/\\]")
  return dir ~= nil and smelt.fs.stat(dir .. "/.smelt-upgrade.lock") ~= nil
end

-- ── restart into an installed upgrade ─────────────────────────────────

-- Why this session cannot restart now, or nil. A restart also drops what
-- runs in the background or waits to be sent.
local function busy_reason()
  local reason = idle.busy_reason()
  if reason then return reason end
  if smelt.signal.get("pending_interaction") then return "a dialog is waiting" end
  if (smelt.signal.get("running_procs") or 0) > 0 then return "a process is running" end
  if (smelt.signal.get("running_agents") or 0) > 0 then return "an agent is running" end
  if smelt.signal.get("auto_continue_status") then return "a continuation is pending" end
  if #smelt.prompt.queued() > 0 then return "prompts are queued" end
end

local function away()
  return not smelt.terminal.is_focused() or smelt.terminal.idle_ms() >= RESTART_AWAY_MS
end

-- Restart into the executable on disk after it loads the user's config.
-- Returns nil and the reason when it cannot. Yields.
local restarting = false
local function restart()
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
  local reason = busy_reason()
  if reason then return nil, reason end
  local ok, restart_err = pcall(smelt.restart)
  if not ok then return nil, tostring(restart_err) end
  return true
end

-- Polls while an installed upgrade waits for this session to go idle.
local restart_poll
local function wants_restart()
  local target = installed_upgrade()
  return mode() == "auto" and target ~= nil and session.restart_blocked ~= target
end

local function try_restart()
  if not wants_restart() or restarting or busy_reason() or not away() then return end
  local target = installed_upgrade()
  smelt.spawn(function()
    local ok, err = restart()
    if ok or err == nil or not wants_restart() or busy_reason() then return end
    -- A config or session that cannot restart stays put until the next
    -- version, and says so once.
    session.restart_blocked = target
    smelt.log.warn("upgrade.restart_blocked", { target = target, error = err })
    smelt.notify.warn(target .. " installed, but this session cannot restart into it: " .. err, "upgrade")
    follow_restart()
    smelt.banner.refresh()
  end)
end

function follow_restart()
  local wanted = wants_restart()
  if wanted and not restart_poll then
    restart_poll = smelt.timer.every(RESTART_POLL_MS, try_restart)
  elseif not wanted and restart_poll then
    restart_poll:remove()
    restart_poll = nil
  end
end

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
  if not status then return "upgrade" end
  if status.running then return nil end
  if status.stage == "installed" then
    return installed_upgrade() and "restart" or nil
  end
  if status.stage == "available" then return "install" end
  if status.stage == "failed" or status.stage == "interrupted" then return "retry" end
  return "check"
end

local function mib(bytes) return string.format("%.1f", (bytes or 0) / 1048576) end

function status_lines(view, width)
  local status = view.status
  local lines = {}
  kit.add(lines, kit.kv(width, "running", smelt.build.display ~= "" and smelt.build.display or ("v" .. smelt.build.version)))
  if view.err then
    lines[#lines + 1] = kit.blank()
    lines[#lines + 1] = { { text = glyphs.err .. " ", style = { fg = "ErrorMsg" } }, { text = "status unavailable", style = { fg = "ErrorMsg" } } }
    kit.add(lines, kit.kv(width, "", view.err, { style = { fg = "ErrorMsg" } }))
    return lines
  end
  if not status then
    lines[#lines + 1] = kit.blank()
    kit.add(lines, kit.empty(view.loaded and "no upgrades yet" or ("reading status" .. glyphs.ell)))
    return lines
  end
  if status.target then kit.add(lines, kit.kv(width, "target", status.target)) end
  local entry = STAGE_VIEW[status.stage] or { "stopped", tostring(status.stage or "unknown") }
  local glyph, gstyle = glyphs.status(entry[1])
  kit.add(lines, kit.kv(width, "status", {
    { text = glyph .. " ", style = gstyle },
    { text = entry[2], style = entry[1] == "failed" and { fg = "ErrorMsg" } or nil },
  }))
  local total = status.total_bytes
  if status.stage == "downloading" and total and total > 0 then
    local ratio = math.min(1, (status.downloaded_bytes or 0) / total)
    local value = string.format("%d%%", math.floor(ratio * 100))
    local size = mib(status.downloaded_bytes) .. " / " .. mib(total) .. " MiB"
    local bar_w = math.max(4, math.min(32, width - kit.LABEL - 2 - 2 - #value - 2 - #size))
    local line = { { text = kit.fit("progress", kit.LABEL) .. "  ", style = kit.MUTED } }
    kit.add(line, kit.meter(ratio, bar_w, { fill = { fg = false } }))
    line[#line + 1] = { text = "  " .. value }
    if width - kit.LABEL - 2 - bar_w - 2 - #value >= #size + 2 then line[#line + 1] = { text = "  " .. size, style = kit.MUTED } end
    lines[#lines + 1] = line
  end
  if status.activity then kit.add(lines, kit.kv(width, "activity", status.activity)) end
  local finished = status.stage == "installed" or status.stage == "failed" or status.stage == "interrupted"
  if status.started_at_ms and (status.running or finished) then
    local ended = status.running and smelt.time.now_ms() or (status.updated_at_ms or smelt.time.now_ms())
    kit.add(lines, kit.kv(width, "elapsed", smelt.text.format_duration(math.max(0, ended - status.started_at_ms))))
  end
  if status.error then kit.add(lines, kit.kv(width, "error", status.error, { style = { fg = "ErrorMsg" } })) end
  return lines
end

smelt.cmd.register("restart", function()
  local reason = busy_reason()
  if reason then
    smelt.notify.warn("cannot restart while " .. reason, "upgrade")
    return
  end
  smelt.spawn(function()
    local ok, err = restart()
    if not ok then smelt.notify.warn("restart failed: " .. err, "upgrade") end
  end)
end, { desc = "restart into the installed smelt and resume this session" })

smelt.cmd.register("upgrade", function(args)
  local action = (args or ""):match("^%s*(.-)%s*$")
  if action == "status" then
    if not status_view then
      local view = { refresh = function() end }
      local win, refresh = kit.body(function(width) return status_lines(view, width) end)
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

local function semver(tag)
  local a, b, c = tostring(tag or ""):match("^v?(%d+)%.(%d+)%.(%d+)")
  if not a then return nil end
  return tonumber(a) * 1e8 + tonumber(b) * 1e4 + tonumber(c)
end

-- Release notes of recent stable releases as markdown, newest first. Each
-- heading marks the running release and the ones after it.
local function fetch_release_notes()
  local response, err = smelt.http.get(RELEASES_URL, {
    headers = {
      ["Accept"] = "application/vnd.github+json",
      ["User-Agent"] = "smelt/" .. smelt.build.version,
    },
    timeout_ms = 15000,
  })
  if not response then return nil, err end
  if response.status ~= 200 then return nil, "github returned HTTP " .. tostring(response.status) end
  local releases = smelt.json.decode(response.body or "")
  if type(releases) ~= "table" then return nil, "unexpected response from github" end
  local running = semver(smelt.build.display) or semver(smelt.build.version)
  local sections = {}
  for _, release in ipairs(releases) do
    local tag = release.tag_name
    if not release.draft and not release.prerelease
        and type(tag) == "string" and tag:match("^v%d+%.%d+%.%d+$") then
      local heading = "# " .. tag
      if type(release.published_at) == "string" then
        heading = heading .. " " .. glyphs.sep .. " " .. release.published_at:sub(1, 10)
      end
      if running and semver(tag) == running then heading = heading .. " " .. glyphs.sep .. " running"
      elseif running and semver(tag) > running then heading = heading .. " " .. glyphs.sep .. " new" end
      local body = type(release.body) == "string" and release.body ~= "" and release.body
        or "_No release notes._"
      sections[#sections + 1] = heading .. "\n\n" .. body:gsub("\r\n", "\n")
    end
  end
  if #sections == 0 then return nil, "no releases found" end
  return table.concat(sections, "\n\n")
end

local function update_known()
  local check = session.check
  if check and check.update then return check.latest end
  local status = session.snapshot and session.snapshot.status
  if status and status.stage == "available" then return status.target end
end

smelt.cmd.register("changelog", function()
  local buf = smelt.buf.new({ mode = "markdown", readonly = true })
  buf:set_source(session.notes or ("_Fetching release notes" .. glyphs.ell .. "_"))
  local text = smelt.ui.text({ buf = buf, interactive = true })
  text:configure({ hide_cursor = true })
  local closed = false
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
    on_close = function() closed = true end,
  })
  if session.notes then return end
  smelt.spawn(function()
    local notes, err = fetch_release_notes()
    session.notes = notes
    if not closed then buf:set_source(notes or ("could not fetch release notes: " .. tostring(err))) end
  end)
end, { desc = "show release notes of recent smelt releases" })
