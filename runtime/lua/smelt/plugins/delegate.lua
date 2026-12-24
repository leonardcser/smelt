-- Give the model workers: other sessions that take a task, answer and keep
-- their context for follow-ups. Workers have no terminal. They outlive this
-- process, and `/resume` lists them.

local json = smelt.json
local submission_status = require("smelt.submission_status")

---@class smelt.plugins.delegate
local M = {}

--- Options of the plugin.
---@class smelt.plugins.delegate.Options
---@field max_workers? integer How many workers may work for one session at once. Defaults to 4.
---@field idle_exit? integer Seconds a worker stays ready for a follow-up. A later one resumes it. Defaults to 600.
---@field model? string Model key of new workers. Defaults to the config's model.

---@type smelt.plugins.delegate.Options
local options = { max_workers = 4, idle_exit = 600 }

-- How many tasks one session remembers.
local MAX_REMEMBERED = 32
-- Runs in every worker after its config, which loads this plugin too.
local WORKER_LUA = "require('smelt.plugins.delegate').work()"

-- By session: its tasks, oldest first, as `{ id, agent, title, task, mode,
-- started_at_ms, background, ended? }`. `id` is the submission, `agent` the
-- session that works on it and `ended` its final status. `background` marks a
-- task whose end the model has not heard. Only the process that has a session
-- open writes its tasks.
local store = smelt.state.persistent("delegate")
local tasks, tasks_of = {}, nil

local function failed(message) return { is_error = true, content = message } end

local function known()
  local session = smelt.session.id()
  if tasks_of ~= session then tasks, tasks_of = store:get(session) or {}, session end
  return tasks
end

local function find(id)
  for _, task in ipairs(known()) do
    if task.id == id then return task end
  end
end

-- Does nothing once the user opened another session.
local function update(id, fields)
  local task = find(id)
  if not task then return end
  for name, value in pairs(fields) do task[name] = value end
  store:set(tasks_of, tasks)
end

local function remember(task)
  local list = known()
  list[#list + 1] = task
  if #list > MAX_REMEMBERED then
    for i, old in ipairs(list) do
      if old.ended then table.remove(list, i); break end
    end
  end
  store:set(tasks_of, list)
end

-- The latest task of `agent`.
local function latest(agent)
  local list = known()
  for i = #list, 1, -1 do
    if list[i].agent == agent then return list[i] end
  end
end

-- One task of each agent: the one it works on, else its latest.
local function current()
  local shown, order = {}, {}
  for _, task in ipairs(known()) do
    local before = shown[task.agent]
    if not before then order[#order + 1] = task.agent end
    if not before or before.ended then shown[task.agent] = task end
  end
  for i, agent in ipairs(order) do order[i] = shown[agent] end
  return order
end

-- What has not ended as far as this session knows, newest first.
local function unfinished(agent)
  local list = {}
  for _, task in ipairs(known()) do
    if not task.ended and (not agent or task.agent == agent) then table.insert(list, 1, task) end
  end
  return list
end

local function receipt(task) return smelt.sessions.get(task.agent):receipt(task.id) end

local function status(task)
  if task.ended then return task.ended end
  local now, ended = submission_status(receipt(task):state())
  if ended then update(task.id, { ended = now }) end
  return now
end

-- Run `fn` as a task that outlives the tool call or turn that asks for it.
local function detached(fn)
  smelt.timer.after(0, function() smelt.spawn(fn) end)
end

-- Wait for `task` and return its status and what to tell the model.
local function finish(task)
  local answer, err = receipt(task):wait()
  local ended = status(task)
  if answer then return "completed", answer.text or "The agent finished without an answer." end
  return ended == "cancelled" and ended or "failed", err
end

local watched = {}

-- Tell the model once a background task ends. Whoever opens this session next
-- does it when this process ends first.
local function watch(task)
  local id = task.id
  if watched[id] then return end
  watched[id] = true
  detached(function()
    local ended, text = finish(task)
    watched[id] = nil
    local now = find(id)
    if not now or not now.background then return end
    smelt.session.deliver({
      event = "agent_ended", agent_id = task.agent, title = task.title, status = ended, body = text,
    })
    update(id, { background = false })
  end)
end

local function watch_remembered()
  for _, task in ipairs(known()) do
    if task.background then watch(task) end
  end
end

-- Agents that a call is giving a task, which is not remembered yet. A new one
-- has no ID, so a table stands for it.
local starting = {}

-- The agents that work, and how many they are.
local function working()
  local agents, count = {}, 0
  for agent in pairs(starting) do agents[agent] = true end
  for _, task in ipairs(unfinished()) do agents[task.agent] = true end
  for _ in pairs(agents) do count = count + 1 end
  return agents, count
end

local submitted = 0

-- Give a new agent or `args.agent` the task, and return what to remember.
local function give(args, mode)
  local now = smelt.time.now_ms()
  local session, err = smelt.sessions.start({
    resume = args.agent, mode = mode, model = not args.agent and options.model or nil,
    unattended = true, idle_exit = options.idle_exit, lua = WORKER_LUA,
  })
  if not session then return nil, "The agent could not start: " .. err end
  submitted = submitted + 1
  local key = "delegate-" .. now .. "-" .. submitted
  local function submit() return session:submit(args.task, { key = key }) end
  local ok, job, refused = pcall(submit)
  if not ok then
    -- The user cancelled this call, but the agent may have the task. The same
    -- key finds it again.
    detached(function()
      local sent = submit()
      if sent then sent:cancel() end
    end)
    error(job, 0)
  end
  if not job then return nil, "The agent did not take the task: " .. refused end
  return {
    id = job.id, agent = session.id, title = args.title, task = args.task, mode = mode,
    started_at_ms = now, background = args.background or false,
  }
end

local function mode_of(args)
  local earlier = args.agent and latest(args.agent)
  return earlier and earlier.mode or args.mode or smelt.signal.get("mode")
end

local AGENT = { type = "string", description = "Agent ID from delegate" }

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
    local wanted = smelt.mode.get(mode_of(args))
    return wanted and wanted.access or mode.access
  end,
  paths = function() return {} end,
  -- The agent itself decides how long the task takes.
  watchdog = { timeout_ms = 0 },
  summary = function(args) return args.title end,
  execute = function(args)
    if args.agent and not latest(args.agent) then return failed("Unknown agent. Use an ID that delegate returned.") end
    for _, task in ipairs(unfinished()) do status(task) end
    while starting[args.agent] do smelt.sleep(20) end
    -- Nothing yields from here until this call counts as starting.
    local agents, count = working()
    if count >= options.max_workers and not agents[args.agent] then
      return failed(count .. " agents already work. Wait for one or stop one.")
    end
    local starter = args.agent or {}
    starting[starter] = true
    local ok, task, err = pcall(give, args, mode_of(args))
    if ok and task then remember(task) end
    starting[starter] = nil
    if not ok then error(task, 0) end
    if not task then return failed(err) end
    if args.background then
      watch(task)
      return json.encode({ agent = task.agent, status = "running" })
    end
    local waited, ended, text = pcall(finish, task)
    if not waited then
      -- The user cancelled this call, so nobody waits for the task any more.
      detached(function() receipt(task):cancel() end)
      error(ended, 0)
    end
    return { is_error = ended ~= "completed", content = "Agent " .. task.agent .. " " .. ended .. ":\n\n" .. text }
  end,
}

tools[2] = {
  name = "check_agents", access = "read",
  description = "Read what your agents are doing without disturbing them. Answers still arrive as usual.",
  parameters = { type = "object", properties = {} },
  execute = function()
    local rows = json.array()
    for _, task in ipairs(unfinished()) do status(task) end
    for _, task in ipairs(current()) do
      local page = smelt.sessions.get(task.agent):messages({ limit = 1 })
      local last = page and page.rows[1]
      rows[#rows + 1] = {
        agent = task.agent, title = task.title, status = status(task),
        last_text = last and last.role == "assistant" and last.text or nil,
      }
    end
    return json.encode(rows)
  end,
}

tools[3] = {
  name = "stop_agent", access = "read",
  description = "Cancel what an agent works on and what waits for it. Other agents keep working, and it can still take a follow-up.",
  parameters = { type = "object", required = { "agent" }, properties = { agent = AGENT } },
  execute = function(args)
    if not latest(args.agent) then return failed("Unknown agent") end
    local err
    -- The newest first, so none of them starts once an older one ends.
    for _, task in ipairs(unfinished(args.agent)) do
      local background = task.background
      -- The model stops it itself, so it need not hear how it ended.
      update(task.id, { background = false })
      local ok, refused = receipt(task):cancel()
      if not ok then
        err = refused
        update(task.id, { background = background })
        if background then watch(task) end
      end
    end
    return err and failed(err) or "Agent stopped"
  end,
}

local function viewer_rows()
  local rows = {}
  for i, task in ipairs(current()) do
    rows[i] = {
      session_id = task.agent, submission = task.id, title = task.title, task = task.task,
      started_at_ms = task.started_at_ms,
    }
  end
  return rows
end

local registered = {
  smelt.events.on("ready", watch_remembered),
  smelt.events.on("session_started", watch_remembered),
}
if smelt.frontend.is_interactive() then
  registered[#registered + 1] = require("smelt.plugins.subagents").add_source(viewer_rows)
end
for _, tool in ipairs(tools) do registered[#registered + 1] = smelt.tools.register(tool) end

--- Make this session a worker: it answers whoever gave it the task and gives
--- no tasks of its own.
function M.work()
  for _, reg in ipairs(registered) do reg:remove() end
  smelt.agent.add_system_prompt(
    "Another agent gave you your tasks and reads only your final answer. Nobody can answer questions or approve calls, "
      .. "so decide yourself and say what you could not do. Report findings and changed files, not your process."
  )
end

--- Change the options. What `opts` leaves out keeps its value.
---@param opts? smelt.plugins.delegate.Options
function M.setup(opts)
  for name, value in pairs(opts or {}) do options[name] = value end
  return M
end

return M
