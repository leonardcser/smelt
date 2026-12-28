-- What a UI calls instead of a function whose home is elsewhere. Each function
-- declares its home where it is registered. What concerns the session runs in
-- the session, and so does work on files, processes and Git if the session is on
-- another machine. The rest runs here.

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

-- A time that passes is no change, so it is told by when it started.
local function elapsed(row)
  row.elapsed_ms = math.max(0, smelt.time.now_ms() - row.started_at_ms)
  return row
end

-- How many calls of each agent a UI knows.
local RECENT_CALLS = 8

-- How functions at home `state` cross. The session sends the value of each
-- whenever it changed: `read` makes it there, and `view` answers a call with it.
-- Without them the function is called and all of its value returned.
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
}

-- The values of the functions at home `state`, for the session to send.
function internal.remote.state()
  local values = {}
  for path, home in pairs(internal.remote.homes) do
    if home == "state" then
      local module, name = path:match("^(.*)%.([^.]+)$")
      local value = (STATE[path] and STATE[path].read or smelt[module][name])()
      values[path] = value == nil and smelt.json.null or value
    end
  end
  return values
end

-- How many answers to searches came from elsewhere. Pickers look again once it
-- changes.
smelt.signal.new("search_answers", 0)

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
      local cancelled = type(err) == "table"
      if not ok then loader:fail(cancelled) end
      if cancelled then error(err, 0) end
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

-- How old an answer must be before a search is asked again: one that is still
-- running, and one that is done.
local RUNNING_MS, DONE_MS = 16, 500

local function no_matches(status, message)
  return {
    items = {}, total_matched = 0, total_files = 0, total_dirs = 0, scanned = 0,
    scanning = false, searching = status == "searching", ready = false, status = status, message = message,
  }
end

-- What stands in for the answer to `query`: that to the longest part of it
-- typed before.
local function stand_in(found, query)
  for last = #query - 1, 0, -1 do
    local typed = query:sub(1, last)
    local page = found[typed] and found[typed].page
    if page and page.ready then
      page = packed(page)
      page.searching, page.status, page.answers = true, "searching", typed
      return page
    end
  end
  return no_matches("searching")
end

-- A search answers at once and is asked again while it runs. Until the session
-- answered, a shorter query stands in for it.
local function search(path)
  -- What was found by the options of a search, then by its query, and all of
  -- it from the oldest on.
  local known, order = {}, {}
  local function keep(options, query)
    local found = known[options] or {}
    known[options] = found
    if not found[query] then
      found[query] = {}
      order[#order + 1] = { options = options, query = query }
      if #order > KEPT then
        local oldest = table.remove(order, 1)
        known[oldest.options][oldest.query] = nil
        if not next(known[oldest.options]) then known[oldest.options] = nil end
      end
    end
    return found[query]
  end
  local function answer(entry, page)
    entry.page = page
    entry.again_ms = smelt.time.now_ms() + ((page.searching or page.scanning) and RUNNING_MS or DONE_MS)
  end
  return function(query, opts)
    local args, options = table.pack(query, opts), smelt.json.encode(opts or {})
    local entry = keep(options, query)
    if coroutine.isyieldable() then
      answer(entry, elsewhere(path, args))
    elseif not entry.asking and (not entry.page or smelt.time.now_ms() >= entry.again_ms) then
      entry.asking = true
      smelt.spawn(function()
        local ok, page = pcall(elsewhere, path, args)
        entry.asking = false
        answer(entry, ok and page or no_matches("error", tostring(page)))
        smelt.signal.set("search_answers", smelt.signal.get("search_answers") + 1)
      end)
    end
    -- The caller may change what it gets.
    return entry.page and packed(entry.page) or stand_in(known[options], query)
  end
end

-- The session's value of `path`, or what this process would say until it told.
local function known(path, own)
  smelt.signal.new(path, nil, { home = "session" })
  local view = STATE[path] and STATE[path].view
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

-- How a function that cannot reach the machine of the session fails: the way it
-- does when it cannot start.
local function raises(message) error(message, 0) end
local FAILS = {
  ["fs.watch"] = raises,
  ["os.open_path"] = function(message) return { opened = false, error = message } end,
  ["program.new"] = raises,
}
local function fails(path, message)
  if FAILS[path] then return FAILS[path](message) end
  return nil, message
end

-- What keeps something open cannot cross.
local function stay(path)
  local message = ("smelt.%s does not reach another machine; smelt.here.%s is for this one"):format(path, path)
  return function() return fails(path, message) end
end

local function program(path, own)
  return function(argv, opts)
    local here_opts = {}
    for name, value in pairs(opts or {}) do here_opts[name] = value end
    local cwd, dir = smelt.os.cwd(), here_opts.cwd
    if dir then cwd = smelt.path.is_absolute(dir) and dir or smelt.path.join(cwd, dir) end
    local command, err = internal.remote.__program(argv, cwd, here_opts.env)
    if not command then return fails(path, err) end
    here_opts.cwd, here_opts.env = nil, nil
    return own(command, here_opts)
  end
end

-- What a UI calls for a function at each home, made of its path and the function
-- of this machine.
local CALLS = { session = wait, guarded = guarded, change = change, state = known, search = search }
if not smelt.frontend.on_session_machine() then
  CALLS.machine, CALLS.program, CALLS.stays = wait, program, stay
end

-- `smelt.here` keeps the functions of this machine. Everything else in it is
-- the same as in `smelt`.
local here = setmetatable({}, { __index = smelt })
smelt.here = here

-- Have `smelt.<path>` run what `call` makes. While the config loads it reads its
-- own files, so it still finds the function of this machine.
local function move(path, call)
  local module, name = path:match("^(.*)%.([^.]+)$")
  local at, home = smelt, here
  for part in module:gmatch("[^.]+") do
    local inner = rawget(home, part) or setmetatable({}, { __index = at[part] })
    rawset(home, part, inner)
    at, home = at[part], inner
  end
  local own = at[name]
  home[name] = own
  local remote = call(path, own)
  at[name] = function(...)
    if smelt.phase() ~= "running" then return own(...) end
    return remote(...)
  end
end

for path, home in pairs(internal.remote.homes) do
  if CALLS[home] then move(path, CALLS[home]) end
end

-- Only a session starts another one.
here.sessions.start = nil

if not smelt.frontend.on_session_machine() then
  local own_cwd, session, find = smelt.os.cwd, smelt.sessions.get, here.sessions.find

  function here.sessions.get(id)
    local found = session(id)
    found.here = true
    return found
  end

  function here.sessions.find(id)
    local found, err = find(id)
    return found and here.sessions.get(found.id), err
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

-- Handles cross as data, without their methods.
local find, start = smelt.sessions.find, smelt.sessions.start

function smelt.sessions.find(id)
  local found, err = find(id)
  return found and smelt.sessions.get(found.id), err
end

function smelt.sessions.start(opts)
  local session, receipt = start(opts)
  if not session then return nil, receipt end
  session = smelt.sessions.get(session.id)
  return session, receipt and session:receipt(receipt.id)
end
