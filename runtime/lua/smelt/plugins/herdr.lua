-- Reports smelt's status and resume command to herdr in a herdr pane.
-- Does nothing elsewhere. See https://herdr.dev/docs/add-herdr-support/

if not smelt.frontend.shows_ui() or smelt.os.getenv("HERDR_ENV") ~= "1" then return end
local bin = smelt.os.getenv("HERDR_BIN_PATH")
local pane = smelt.os.getenv("HERDR_PANE_ID")
if not bin or bin == "" or not pane or pane == "" then return end

local IDENTITY = { "--source", "smelt", "--agent", "smelt" }

-- herdr ignores a report numbered at or below the last, even across
-- restarts, so numbers follow the clock.
local last_seq = 0
local function next_seq()
  last_seq = math.max(last_seq + 1, smelt.time.now_ms())
  return tostring(last_seq)
end

local function command(verb, extra)
  local args = { "pane", verb, pane }
  -- `extra` can end with `-- <resume command>`, so it goes last.
  for _, list in ipairs({ IDENTITY, { "--seq", next_seq() }, extra }) do
    for _, arg in ipairs(list) do args[#args + 1] = arg end
  end
  return args
end

-- herdr rejects the whole report if the resume command starts with a path.
local function resume_argv()
  local argv = smelt.session.resume_argv()
  if argv and argv[1]:match("^[%w_.][%w_.-]*$") then return argv end
end

local function report_args(state, resume)
  local extra = { "--state", state }
  if resume then
    for _, arg in ipairs({ "--agent-session-id", smelt.session.id(), "--" }) do extra[#extra + 1] = arg end
    for _, arg in ipairs(resume) do extra[#extra + 1] = arg end
  end
  return command("report-agent", extra)
end

-- Changes made while a report is in flight collapse into one follow-up.
local sent, in_flight, dirty

local function flush()
  if in_flight then
    dirty = true
    return
  end
  local state = smelt.signal.get("agent_status")
  local resume = resume_argv()
  local key = state .. "\0" .. table.concat(resume or {}, "\0")
  if key == sent then return end
  smelt.spawn(function()
    local ok, result, err = pcall(smelt.here.process.run, bin, report_args(state, resume), { timeout_ms = 5000 })
    in_flight = false
    if not ok then
      -- Cancelled by a session switch; a cancelled task cannot spawn.
      smelt.timer.after(0, flush)
      return
    end
    if result and result.timed_out then
      err = "timed out"
    elseif result and result.exit_code ~= 0 then
      err = "exited with status " .. result.exit_code .. ": " .. result.stderr
    end
    if err then
      smelt.log.warn("herdr_report_failed", { error = err })
    else
      sent = key
    end
    if dirty then flush() end
  end)
  in_flight, dirty = true, false
end

smelt.signal.on({ "agent_status", "session_epoch", "transcript_empty" }, flush)
smelt.events.on("ready", flush)

-- Release only when the user quits: a release drops the resume command.
-- The process is about to exit, so release synchronously.
smelt.events.on("unload", function(ctx)
  if ctx.reason ~= "quit" then return end
  local argv = command("release-agent", {})
  table.insert(argv, 1, bin)
  os.execute(smelt.shell.join(argv) .. " >/dev/null 2>&1")
end)
