-- Give the model agents: other sessions that take a task, answer and keep
-- their context for follow-ups. They have no terminal and outlive this
-- process, and `/resume` lists them. The model gives tasks with a tool, or with
-- `smelt session start` in a script.

local json = smelt.json
local started_sessions = require("smelt.started_sessions")

---@class smelt.plugins.delegate
local M = {}

--- Options of the plugin.
---@class smelt.plugins.delegate.Options
---@field max_workers? integer How many agents may work for one session at once, and how many for one command. Defaults to 4.
---@field max_per_command? integer How many agents one command may start. Defaults to 100.
---@field idle_exit? integer Seconds an agent stays ready for a follow-up. A later one resumes it. Defaults to 600.
---@field model? string Model key of new agents on this machine. Defaults to the config's model.
---@field hosts? string[] Other machines that agents may work on, by the names `ssh` knows them by. smelt runs there with the config, keys and files of that machine. Defaults to none.

---@type smelt.plugins.delegate.Options
local options = { max_workers = 4, max_per_command = 100, idle_exit = 600, hosts = {} }

-- What every agent starts with. It loads the config first, so this plugin too.
local function defaults()
  return {
    unattended = true, idle_exit = options.idle_exit,
    lua = "require('smelt.plugins.delegate').work()",
  }
end

local function failed(message) return { is_error = true, content = message } end

-- Run `fn` as a task that outlives the tool call or turn that asks for it.
local function detached(fn)
  smelt.timer.after(0, function() smelt.spawn(fn) end)
end

-- How many tasks each agent has from this process. A new agent has no ID yet,
-- so a table stands for it.
local active = {}

local function working()
  local count = 0
  for _ in pairs(active) do count = count + 1 end
  return count
end

local function take(agent) active[agent] = (active[agent] or 0) + 1 end

local function release(agent)
  active[agent] = active[agent] > 1 and active[agent] - 1 or nil
end

-- Wait for `job`, which `take` counts, and return how it ended and what to
-- tell the model.
local function finish(job)
  local waited, answer, err = pcall(job.wait, job)
  release(job.session.id)
  if not waited then error(answer, 0) end
  if answer then return "completed", answer.text or "The agent finished without an answer." end
  return started_sessions.outcome(job) == "cancelled" and "cancelled" or "failed", err
end

-- By session: the background tasks whose end its model has not heard, as
-- `{ agent, title }` by submission.
local unheard = smelt.state.persistent("background_agents")

local function remember(id, task)
  unheard:update(smelt.session.id(), function(tasks)
    tasks = tasks or {}
    tasks[id] = task
    return next(tasks) and tasks or nil
  end)
end

local watched = {}

-- Tell the model once a background task ends. Whoever opens this session next
-- does it when this process ends first.
local function watch(id, task)
  if watched[id] then return end
  watched[id] = true
  take(task.agent)
  detached(function()
    local ended, text = finish(smelt.sessions.get(task.agent):receipt(id))
    watched[id] = nil
    -- The user may have opened another session meanwhile.
    if not (unheard:get(smelt.session.id()) or {})[id] then return end
    smelt.session.deliver({
      event = "agent_ended", agent_id = task.agent, title = task.title, status = ended, body = text,
    })
    remember(id, nil)
  end)
end

local function watch_unheard()
  for id, task in pairs(unheard:get(smelt.session.id()) or {}) do watch(id, task) end
end

local AGENT = { type = "string", description = "Agent ID from delegate" }

-- Parameters of `delegate` once there are other machines to choose from.
local function elsewhere()
  return {
    host = {
      type = "string", enum = options.hosts,
      description = "Machine that a new agent works on instead of this one. Its files are not those here, "
        .. "so name the repository and branch in the task and exchange work through Git. "
        .. "In a command with `agents` it is `smelt session start --host`.",
    },
    cwd = { type = "string", description = "Directory on `host` to work in, such as ~/src/app. Defaults to the home directory." },
  }
end

local function allowed(host)
  for _, name in ipairs(options.hosts) do
    if name == host then return true end
  end
  return false
end

local tools = {}

tools[1] = {
  name = "delegate",
  description = "Give a task to another agent that works in the same directory with a context of its own. "
    .. "It knows nothing of this conversation, so state the goal, the relevant files and what to report. "
    .. "Returns its final answer. Call it several times in one step to work in parallel, but never let two agents change the same files. "
    .. "Do small tasks yourself.",
  parameters = {
    type = "object", required = { "title", "task" },
    properties = {
      title = { type = "string", description = "Three to five words that name the task" },
      task = { type = "string", description = "The complete task" },
      agent = { type = "string", description = "Agent ID of an earlier task to follow up on. It keeps its context." },
      mode = { type = "string", description = "Mode of a new agent, such as read. Defaults to the current mode." },
      background = { type = "boolean", description = "Return at once. Its answer arrives as a message when it ends, so do not poll." },
    },
  },
  access = function(args, mode)
    local wanted = not args.agent and args.mode and smelt.mode.get(args.mode)
    return wanted and wanted.access or mode.access
  end,
  paths = function() return {} end,
  -- The agent itself decides how long the task takes.
  watchdog = { timeout_ms = 0 },
  summary = function(args) return args.title end,
  execute = function(args)
    local earlier, unknown
    if args.agent then
      earlier, unknown = started_sessions.find(args.agent)
      if not earlier then return failed(unknown or "Unknown agent. Use an ID that delegate returned.") end
    elseif args.host and not allowed(args.host) then
      return failed("Agents may not work on '" .. args.host .. "'")
    elseif args.cwd and not args.host then
      return failed("cwd needs host. On this machine agents work in this directory.")
    end
    local agent = args.agent or {}
    if not active[agent] and working() >= options.max_workers then
      return failed(working() .. " agents already work. Wait for one or stop one.")
    end
    local start = defaults()
    start.task = args.task
    if earlier then
      start.resume, start.mode = args.agent, earlier.mode
    else
      start.mode, start.host, start.cwd = args.mode, args.host, args.cwd
      -- Another machine has models of its own.
      start.model = not args.host and options.model or nil
    end
    take(agent)
    local ok, session, job = pcall(started_sessions.start, start)
    if ok and session then take(session.id) end
    release(agent)
    if not ok then error(session, 0) end
    if not session then return failed("The agent could not start: " .. job) end
    if args.background then
      local task = { agent = session.id, title = args.title }
      remember(job.id, task)
      watch(job.id, task)
      release(session.id)
      return json.encode({ agent = session.id, status = "running" })
    end
    local waited, ended, text = pcall(finish, job)
    if not waited then
      -- The user cancelled this call, so nobody waits for the task any more.
      detached(function() job:cancel() end)
      error(ended, 0)
    end
    return { is_error = ended ~= "completed", content = "Agent " .. session.id .. " " .. ended .. ":\n\n" .. text }
  end,
}

tools[2] = {
  name = "check_agents", access = "read",
  description = "Read what your agents are doing without disturbing them. Answers still arrive as usual.",
  parameters = { type = "object", properties = {} },
  execute = function()
    local agents, unreachable = started_sessions.list()
    if not agents then return failed(unreachable) end
    local rows = json.array()
    for _, agent in ipairs(agents) do
      local page = smelt.sessions.get(agent.id):messages({ limit = 1 })
      local last = page and page.rows[1]
      rows[#rows + 1] = {
        agent = agent.id, title = agent.title or agent.task, status = started_sessions.status(agent.id),
        last_text = last and last.role == "assistant" and last.text or nil,
      }
    end
    for host, why in pairs(unreachable) do rows[#rows + 1] = { host = host, unreachable = why } end
    return json.encode(rows)
  end,
}

tools[3] = {
  name = "stop_agent", access = "read",
  description = "Cancel what an agent works on and what waits for it. Other agents keep working, and it can still take a follow-up.",
  parameters = { type = "object", required = { "agent" }, properties = { agent = AGENT } },
  execute = function(args)
    local known, unknown = started_sessions.find(args.agent)
    if not known then return failed(unknown or "Unknown agent") end
    -- The model stops it itself, so it need not hear how it ended.
    local forgotten = {}
    for id, task in pairs(unheard:get(smelt.session.id()) or {}) do
      if task.agent == args.agent then
        forgotten[id] = task
        remember(id, nil)
      end
    end
    local err = started_sessions.stop(args.agent)
    if not err then return "Agent stopped" end
    for id, task in pairs(forgotten) do
      remember(id, task)
      watch(id, task)
    end
    return failed(err)
  end,
}

local registered = {}
-- The tools by name, so that new options replace them.
local function register(tool)
  if registered[tool.name] then registered[tool.name]:remove() end
  registered[tool.name] = smelt.tools.register(tool)
end

if smelt.frontend.runs_session() then
  registered = {
    smelt.events.on("ready", watch_unheard),
    smelt.events.on("session_started", watch_unheard),
    require("smelt.tools.bash").let_start_sessions(function()
      local start = defaults()
      start.model = options.model
      return {
        limit = options.max_per_command, at_once = options.max_workers, start = start,
        hosts = #options.hosts > 0 and options.hosts or nil,
      }
    end),
  }
  for _, tool in ipairs(tools) do register(tool) end
end

--- Make this session an agent of another one: it answers whoever gave it the
--- task and gives no tasks of its own.
function M.work()
  for _, reg in pairs(registered) do reg:remove() end
  smelt.agent.add_system_prompt(
    "Another agent gave you your tasks and reads only your final answer. Nobody can answer questions or approve calls, "
      .. "so decide yourself and say what you could not do. Report findings and changed files, not your process."
  )
end

--- Change the options. What `opts` leaves out keeps its value.
---@param opts? smelt.plugins.delegate.Options
function M.setup(opts)
  for name, value in pairs(opts or {}) do options[name] = value end
  local delegate = tools[1]
  local properties = delegate.parameters.properties
  properties.host, properties.cwd = nil, nil
  if #options.hosts > 0 then
    for name, property in pairs(elsewhere()) do properties[name] = property end
  end
  if registered.delegate then register(delegate) end
  return M
end

return M
