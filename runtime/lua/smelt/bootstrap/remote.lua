-- The home of every API function that a UI calls. What concerns the session
-- runs in the session, and so does work on files, processes and Git if the
-- session is on another machine. The rest runs here.

local internal = __smelt_internal

-- `value` as data. `send(diff)` gives the data of a diff, which becomes
-- `{ ["$diff"] = data }`. A function becomes `{ ["$callback"] = n }` with its
-- place in `callbacks`.
local function packed(value, send, callbacks)
  local kind = type(value)
  if kind == "function" and callbacks then
    callbacks[#callbacks + 1] = value
    return { ["$callback"] = #callbacks }
  end
  if kind == "userdata" and value ~= smelt.json.null then return { ["$diff"] = send(value) } end
  if kind ~= "table" then return value end
  local data = setmetatable({}, getmetatable(value))
  for key, item in pairs(value) do data[key] = packed(item, send, callbacks) end
  return data
end

-- What `packed` made data of. `receive(data)` gives the diff of its data, and a
-- function gives its arguments to `callback(n, ...)`.
local function unpacked(value, receive, callback)
  if type(value) ~= "table" then return value end
  local id, diff = value["$callback"], value["$diff"]
  if id and callback then return function(...) callback(id, ...) end end
  if diff then return receive(diff) end
  for key, item in pairs(value) do value[key] = unpacked(item, receive, callback) end
  return value
end

local function received(start, data)
  local diff, err = internal.await("smelt.git.diff", start, data)
  return diff or error(err, 0)
end

-- What only a UI calls in the session, for the diffs that it shows.
local FOR_UI = {
  ["$diff.text"] = function(id, lines) return internal.diff.__kept_text(id, lines) end,
  ["$diff.release"] = function(id) internal.diff.__release(id) end,
}

-- Run a public function for a UI elsewhere and report its results. The UI may
-- take what its callbacks get, and stop it once `cancelled` resumes a wait.
function internal.remote.serve(path, args, reply, callback, cancelled)
  local call = smelt.spawn(function()
    local ok, results = pcall(function()
      unpacked(args, function(data) return received(internal.diff.__receive_back, data) end, callback)
      local fn = FOR_UI[path]
      if not fn then
        fn = smelt
        for name in path:gmatch("[^.]+") do fn = type(fn) == "table" and fn[name] or nil end
      end
      if type(fn) ~= "function" then error("the session has no smelt." .. path, 0) end
      return packed(table.pack(fn(table.unpack(args, 1, args.n))), internal.diff.__send)
    end)
    if not ok then return reply(false, tostring(results)) end
    reply(true, table.unpack(results, 1, results.n))
  end)
  smelt.spawn(function()
    smelt.task.external(cancelled)
    call:remove()
  end)
end

-- The registrations of commands that only the session has.
local offered = {}

-- Take the commands that the session runs. They are never called here: the UI
-- sends their line to the session.
function internal.remote.offer_commands(commands)
  for _, reg in ipairs(offered) do reg:remove() end
  offered = {}
  local own = {}
  for _, command in ipairs(smelt.cmd.list()) do own[command.name] = true end
  for _, command in ipairs(commands or {}) do
    if not own[command.name] then
      offered[#offered + 1] = smelt.cmd.register(command.name, function() end, {
        description = command.desc, args = command.args, busy = command.busy, home = "session",
      })
    end
  end
end

--- The API of the machine this UI runs on. It equals `smelt` unless the UI
--- shows a session of another machine, where `smelt.fs`, `smelt.process`, `smelt.git`
--- and other functions act on the session's machine. Functions that keep
--- something open, such as `smelt.process.spawn` and `smelt.fs.watch`, then
--- fail outside `smelt.here`.
---@type table
smelt.here = smelt

-- These need a task, and answer once the session did.
local WAITS = {
  "auth.managed_usage", "auth.redeem_usage_reset", "auth.request", "auth.usage_scope", "auth.usage_status",
  "mcp.list", "mcp.tools",
  "model.preferred",
  "permissions.allowed",
  "process.output", "process.spawn_bg",
  "sandbox.status",
  "session.context_breakdown", "session.fork_aside", "session.message_image", "session.model_messages",
  "session.rewind_points",
  "sessions.list", "sessions.live", "sessions.search",
  "skills.body", "skills.content", "skills.list",
  "trust.status",
  "worktree.dir", "worktree.enter", "worktree.list",
}

-- The same for requests with a guard, which only this side can check.
local GUARDED = { "engine.ask", "engine.compact" }

-- The same for what only needs the machine of the session.
local MACHINE = {
  "fs.copy", "fs.glob", "fs.mkdir", "fs.read", "fs.read_dir", "fs.remove", "fs.rename", "fs.stat", "fs.write",
  "git.diff", "git.discard", "git.history", "git.repo", "git.stage", "git.stats",
  "image.display_snapshot", "image.read_as_data_url",
  "process.run",
}

-- What every UI knows of the session at any time, by the function that returns
-- it. The session sends a value whenever it changed: `read` makes it there, and
-- `view` answers a call with it. The defaults call the function and return all.
-- A time that passes is no change, so it is told by when it started.
local function elapsed(row)
  row.elapsed_ms = math.max(0, smelt.time.now_ms() - row.started_at_ms)
  return row
end

-- How many calls of each agent a UI knows.
local RECENT_CALLS = 8

local STATE = {
  ["agent.recent_calls"] = {
    read = function()
      local calls = {}
      for _, run in ipairs(smelt.agent.runs(smelt.session.id())) do
        if run.started_at_ms then
          local recent = smelt.agent.recent_calls(run.session_id, RECENT_CALLS)
          calls[run.session_id] = recent
          if run.call_id then calls[run.call_id] = recent end
        end
      end
      return calls
    end,
    view = function(calls, agent, limit)
      local recent = calls[agent]
      return recent and table.move(recent, math.max(1, #recent - limit + 1), #recent, 1, {})
    end,
  },
  ["agent.runs"] = {
    read = function()
      local runs = smelt.agent.runs(smelt.session.id())
      for _, run in ipairs(runs) do run.elapsed_ms = nil end
      return runs
    end,
    view = function(runs, parent_id)
      if parent_id ~= smelt.session.id() then return {} end
      for _, run in ipairs(runs) do
        if run.started_at_ms then elapsed(run) end
      end
      return runs
    end,
  },
  ["mcp.status"] = { view = function(servers, name) if name then return servers[name] end return servers end },
  ["model.capabilities"] = {},
  ["model.config"] = {},
  ["model.list"] = {},
  ["model.pricing"] = {},
  ["model.status"] = {},
  ["permissions.directories"] = {},
  ["process.list"] = {
    read = function()
      local jobs = smelt.process.list({ finished = true })
      for _, job in ipairs(jobs) do
        if job.running then job.elapsed_ms = nil end
      end
      return jobs
    end,
    view = function(jobs, opts)
      local out = {}
      for _, job in ipairs(jobs) do
        if job.running then elapsed(job) end
        if job.running and not job.stopping or opts and opts.finished then out[#out + 1] = job end
      end
      return out
    end,
  },
  ["workspace.projects"] = {},
}

-- A search answers at once and is asked again while it runs. Until the session
-- answered, it looks like one that found nothing yet.
local SEARCHES = { "files.search" }

-- The values of `STATE`, for the session to send.
function internal.remote.state()
  local values = {}
  for path, entry in pairs(STATE) do
    local module, name = path:match("^(.*)%.([^.]+)$")
    local value = (entry.read or smelt[module][name])()
    values[path] = value == nil and smelt.json.null or value
  end
  return values
end

-- These change the session. Outside a task they return at once and report a
-- failure as a notice.
local CHANGES = {
  "agent.stop",
  "engine.submit_command",
  "files.accept",
  "model.set_preferred",
  "permissions.allow", "permissions.clear", "permissions.grant_directory", "permissions.revoke_directory",
  "process.detach_foreground", "process.stop",
  "session.accept_messages", "session.checkpoint", "session.context_note", "session.control", "session.deliver",
  "session.retry_persistence",
  "session.set_title", "session.switch_cwd",
  "sessions.delete",
  "trust.mark",
  "workspace.attach", "workspace.detach",
}

-- These keep something open on the machine they run on, so they cannot cross.
-- On another machine each fails the way it does when it cannot start.
local function raises(message) error(message, 0) end
local function returns(message) return nil, message end
local STAYS = {
  ["document.file"] = returns,
  ["files.grep"] = returns,
  ["fs.watch"] = raises,
  ["os.open_path"] = function(message) return { opened = false, error = message } end,
  ["process.spawn"] = returns,
  ["rpc.start"] = returns,
  ["terminal.open_editor"] = returns,
}

-- These run a program on the machine of the session and show it here.
local PROGRAMS = { ["program.new"] = raises, ["terminal.run"] = returns }

-- The rest of the modules above. The UI answers from what the session told it,
-- sends a request of its own, keeps a registration that has no effect there, or
-- raises because only the session can do it.
local OWN = {
  "agent.add_system_prompt",
  "document.text",
  "engine.cancel", "engine.on_context_limit", "engine.on_prepare_request", "engine.on_response",
  "engine.state", "engine.summary_prefix",
  "files.filter", "files.rules",
  "image.label_from_path", "image.new",
  "mcp.register",
  "model.fast", "model.set", "model.set_fast",
  "os.cwd", "os.exe_path", "os.getenv", "os.open_url", "os.platform", "os.setenv", "os.unsetenv",
  "permissions.check", "permissions.paths", "permissions.rule",
  "process.follow",
  "program.list", "program.open",
  "reasoning.cycle", "reasoning.cycle_list", "reasoning.options", "reasoning.set", "reasoning.source",
  "session.fork", "session.id", "session.info", "session.reset", "session.resume_argv", "session.rewind_to",
  "session.status",
  "sessions.clear_preview", "sessions.current", "sessions.get", "sessions.load", "sessions.render_preview", "sessions.start",
  "terminal.bell", "terminal.clear_title", "terminal.idle_ms", "terminal.info", "terminal.key_idle_ms",
  "terminal.osc9_notify", "terminal.set_title", "terminal.size",
}

-- Functions of `smelt` itself. They act on the UI.
local OWN_FUNCTIONS = {
  "detach", "extend", "focus", "guard", "ns", "phase", "quit", "quit_check", "reload", "restart", "sleep", "spawn",
  "unsaved_check",
}

-- Modules about the UI and its machine, or the same wherever they run.
local OWN_MODULES = {
  "banner", "bar", "buf", "build", "builtins", "cli", "clipboard", "cmd", "confirm", "dialog", "diff", "events",
  "frontend", "fuzzy", "headerline", "here", "html", "http", "input", "json", "keymap", "layout", "list", "log",
  "lsp", "messages", "mode", "notifications", "notify", "overlay", "paint", "path", "perf", "picker", "prompt",
  "provider", "question", "reg", "settings", "shell", "signal", "sqlite", "state", "statusline", "style", "task",
  "text", "theme", "time", "timer", "tips", "tools", "transcript", "ui", "vim", "win", "work",
}

internal.remote.homes = {
  functions = { WAITS, GUARDED, MACHINE, SEARCHES, CHANGES, OWN, OWN_FUNCTIONS },
  by_name = { STATE, STAYS, PROGRAMS },
  modules = OWN_MODULES,
}

if not internal.remote._shows_session() then return end

local error_mt = { __tostring = function(err) return err.message end }

-- Whether a request raised `err` because the UI went on to another session.
local function session_left(err) return type(err) == "table" and err.kind == "session_left" end

local received_diff

-- Call `smelt.<path>` in the session and return its packed results. Callbacks
-- in `args` run in this task meanwhile, and the call stops with the task. Raises
-- `{ kind = "session_left" }` if the UI goes on to another session before the
-- results come.
local function request(path, args)
  local callbacks = {}
  local call = internal.remote.__call(path, packed(args, internal.diff.__send_back, callbacks))
  local results
  repeat
    local next, err, kind = internal.await("smelt." .. path, function() return call:next() end)
    if not next then error(kind and setmetatable({ kind = kind, message = err }, error_mt) or err, 0) end
    if next.callback then callbacks[next.callback](table.unpack(next.args)) end
    results = next.results
  until results
  local values = { n = #results }
  for i, value in ipairs(results) do
    if value ~= smelt.json.null then values[i] = unpacked(value, received_diff) end
  end
  return values
end

local function elsewhere(path, args)
  local results = request(path, args)
  return table.unpack(results, 1, results.n)
end

-- Get the lines of the diff that the session keeps as `id` when `loader` wants
-- them, until no view of the diff is left.
local function load_text(id, loader)
  local told = false
  local wanted = loader:wanted()
  while wanted do
    local ok, err = #wanted > 0, nil
    if ok then
      ok, err = pcall(function() loader:fill(wanted, (elsewhere("$diff.text", table.pack(id, wanted)))) end)
      -- It was cancelled.
      if type(err) == "table" then error(err, 0) end
      if not ok and not told then smelt.notify.error("cannot show all lines: " .. tostring(err)) end
      told = not ok
    end
    if not ok then smelt.task.external(function(task) loader:resume(task) end) end
    wanted = loader:wanted()
  end
  elsewhere("$diff.release", table.pack(id))
end

function received_diff(data)
  local diff = received(internal.diff.__receive, data)
  local id, loader = internal.diff.__loader(diff)
  -- The diff may outlive the task that asked for it.
  internal.spawn_reader(function() load_text(id, loader) end)
  return diff
end

-- How many searches keep what they found.
local KEPT = 32

local function no_matches(status, message)
  return {
    items = {}, total_matched = 0, total_files = 0, total_dirs = 0, scanned = 0,
    scanning = false, searching = status == "searching", ready = false, status = status, message = message,
  }
end

local function search(path)
  -- What each search found by its arguments, and those from the oldest on.
  local known, order = {}, {}
  return function(...)
    local args = table.pack(...)
    local key = smelt.json.encode(args)
    local found = known[key]
    if not found then
      found = { page = no_matches("searching") }
      known[key] = found
      order[#order + 1] = key
      if #order > KEPT then known[table.remove(order, 1)] = nil end
    end
    if coroutine.isyieldable() then
      found.page = elsewhere(path, args)
    elseif not found.asking then
      found.asking = true
      smelt.spawn(function()
        local ok, page = pcall(elsewhere, path, args)
        found.asking = false
        found.page = ok and page or no_matches("error", tostring(page))
      end)
    end
    return found.page
  end
end

-- The session's value of `path`, or what this process would say until it told.
local function known(path, view, own)
  smelt.signal.new(path, nil, { home = "session" })
  return function(...)
    local value = smelt.signal.get(path)
    if value == nil then return own(...) end
    if view then return view(value, ...) end
    return value
  end
end

-- How long a command waits for the session before it says so.
local LOADING_MS = 150

-- Run `fn`. If a command has to wait for it, the indicator of the prompt tells
-- that it loads.
local function loading(fn, ...)
  if not internal.task.in_command() then return fn(...) end
  local busy
  local timer = smelt.timer.after(LOADING_MS, function() busy = smelt.work.busy("loading") end)
  local results = table.pack(pcall(fn, ...))
  timer:remove()
  if busy then busy:remove() end
  if not results[1] then error(results[2], 0) end
  return table.unpack(results, 2, results.n)
end

local function wait(path)
  return function(...)
    internal.require_yieldable("smelt." .. path)
    return loading(elsewhere, path, table.pack(...))
  end
end

local function without_guard(spec)
  local out = {}
  for name, value in pairs(spec) do out[name] = value end
  out.guard = nil
  return out
end

local function guarded(path)
  return function(spec)
    internal.require_yieldable("smelt." .. path)
    local guard, sent = spec.guard, without_guard(spec)
    local function alive() return not guard or guard:alive() end
    for name, value in pairs(sent) do
      if type(value) == "function" then
        sent[name] = function(...)
          if alive() then value(...) end
        end
      end
    end
    local cancelled = { kind = "cancelled", message = "cancelled" }
    if not alive() then return nil, cancelled end
    local ok, results = pcall(request, path, { sent, n = 1 })
    local left = not ok and session_left(results)
    if not ok and not left then error(results, 0) end
    if left or not alive() then return nil, cancelled end
    return table.unpack(results, 1, results.n)
  end
end

local function change(path)
  return function(...)
    local args = table.pack(...)
    local guard = type(args[1]) == "table" and args[1].guard
    if guard then
      if not guard:alive() then return false end
      args[1] = without_guard(args[1])
    end
    if coroutine.isyieldable() then return elsewhere(path, args) end
    smelt.spawn(function()
      local ok, err = pcall(elsewhere, path, args)
      if not ok and not session_left(err) then smelt.notify.error(tostring(err)) end
    end)
    return true
  end
end

-- `smelt.here` keeps the functions of this machine. Everything else in it is
-- the same as in `smelt`.
local here = setmetatable({}, { __index = smelt })
smelt.here = here

-- Give `smelt.<path>` its home, and return the function of this machine. While
-- the config loads it reads its own files, so it still finds that one.
local function move(path, remote)
  local module, name = path:match("^(.*)%.([^.]+)$")
  local at, home = smelt, here
  for part in module:gmatch("[^.]+") do
    local inner = rawget(home, part) or setmetatable({}, { __index = at[part] })
    rawset(home, part, inner)
    at, home = at[part], inner
  end
  if not at then return end
  local own = at[name]
  home[name] = own
  at[name] = function(...)
    if own and smelt.phase() ~= "running" then return own(...) end
    return remote(...)
  end
  return own
end

for _, path in ipairs(WAITS) do move(path, wait(path)) end
for _, path in ipairs(GUARDED) do move(path, guarded(path)) end
for _, path in ipairs(SEARCHES) do move(path, search(path)) end
for _, path in ipairs(CHANGES) do move(path, change(path)) end
for path, entry in pairs(STATE) do
  local own
  own = move(path, known(path, entry.view, function(...) return own(...) end))
end

if not smelt.frontend.on_session_machine() then
  for _, path in ipairs(MACHINE) do move(path, wait(path)) end
  for path, fail in pairs(STAYS) do
    local message = ("smelt.%s does not reach another machine; smelt.here.%s is for this one"):format(path, path)
    move(path, function() return fail(message) end)
  end
  for path, fail in pairs(PROGRAMS) do
    local own
    own = move(path, function(argv, opts)
      local here_opts = {}
      for name, value in pairs(opts or {}) do here_opts[name] = value end
      local cwd, dir = smelt.os.cwd(), here_opts.cwd
      if dir then cwd = smelt.path.is_absolute(dir) and dir or smelt.path.join(cwd, dir) end
      local command, err = internal.remote.__program(argv, cwd, here_opts.env)
      if not command then return fail(err) end
      here_opts.cwd, here_opts.env = nil, nil
      return own(command, here_opts)
    end)
  end

  local own_cwd, session = smelt.os.cwd, smelt.sessions.get

  function here.sessions.get(id)
    local found = session(id)
    found.here = true
    return found
  end

  function here.program.open(argv, opts)
    return internal.program.open(here.program.new, argv, opts)
  end

  -- A session that this UI just went to may not have told its directory yet.
  function smelt.os.cwd()
    if smelt.phase() ~= "running" then return own_cwd() end
    local cwd = internal.remote._session_cwd()
    if cwd then return cwd end
    if coroutine.isyieldable() and internal.task.in_task() then
      return (elsewhere("os.cwd", table.pack()))
    end
    return own_cwd()
  end
end

function smelt.sessions.start(opts)
  local session, receipt = table.unpack(request("sessions.start", table.pack(opts)), 1, 2)
  if not session then return nil, receipt end
  session = smelt.sessions.get(session.id)
  return session, receipt and session:receipt(receipt.id)
end
