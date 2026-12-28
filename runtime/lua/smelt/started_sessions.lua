-- The sessions that this one started, whether a plugin did it or a command of
-- its agent, on this machine and others. Everything here waits, so call it in a
-- task.

local M = {}

local PENDING = { queued = "queued", preparing = "running", running = "running" }

-- How a submission stands, in the words that agents of a backend use too, from
-- its `Receipt:state()`. One that its session no longer knows counts as failed.
---@param state? table
---@return "queued"|"running"|"completed"|"failed"|"cancelled"
local function status_of(state)
  if not state then return "failed" end
  if PENDING[state.state] then return PENDING[state.state] end
  if state.state == "complete" then return "completed" end
  local cancelled = state.state == "withdrawn" or type(state.error) == "table" and state.error.kind == "cancelled"
  return cancelled and "cancelled" or "failed"
end

-- The outcome of a submission that ended, to tell a cancelled one apart.
---@param job smelt.sessions.Receipt
function M.outcome(job) return status_of(job:state()) end

-- The other machines that each session started some on, as sets by its ID. The
-- signal has those of this session, also for UIs elsewhere.
local stored = smelt.state.persistent("agent_hosts")
smelt.signal.new("agent_hosts", {}, { home = "session" })

if smelt.frontend.runs_session() then
  local watch
  local function publish()
    if watch then watch:remove() end
    local id = smelt.session.id()
    watch = stored:on_change(id, function(hosts) smelt.signal.set("agent_hosts", hosts or {}) end)
    smelt.signal.set("agent_hosts", stored:get(id) or {})
  end
  smelt.events.on("ready", publish)
  smelt.events.on("session_started", publish)
end

-- Those on the machine `host`, or on this one.
local function list_on(host)
  local me = smelt.session.id()
  local saved, err = smelt.sessions.list({ host = host, started_by = me })
  if not saved then return nil, err end
  local live
  live, err = smelt.sessions.live({ host = host })
  if not live then return nil, err end
  local by_id = {}
  for _, row in ipairs(saved) do
    by_id[row.id] = {
      id = row.id, title = row.title, task = row.subtitle, mode = row.mode,
      created_at_ms = row.created_at_ms, updated_at_ms = row.updated_at_ms,
    }
  end
  for _, running in ipairs(live) do
    if running.started_by == me then
      local row = by_id[running.id] or { id = running.id, created_at_ms = running.created_at_ms }
      row.title, row.live = running.title or row.title, running
      by_id[running.id] = row
    end
  end
  return by_id
end

-- Every one, oldest first, as `{ id, title?, task?, mode?, created_at_ms,
-- updated_at_ms?, live? }`. `live` is its row in `smelt.sessions.live` while a
-- process runs it. The second table tells by machine why one could not say.
---@return table[]?, table<string, string>|string
function M.list()
  local by_id, err = list_on()
  if not by_id then return nil, err end
  local rows, unreachable, asks = {}, {}, {}
  local hosts = smelt.frontend.runs_session() and (stored:get(smelt.session.id()) or {}) or smelt.signal.get("agent_hosts")
  for host in pairs(hosts) do
    asks[#asks + 1] = function()
      local found, why = list_on(host)
      if not found then unreachable[host] = why end
      for id, row in pairs(found or {}) do by_id[id] = row end
    end
  end
  smelt.task.all(table.unpack(asks))
  for _, row in pairs(by_id) do rows[#rows + 1] = row end
  table.sort(rows, function(a, b)
    if a.created_at_ms ~= b.created_at_ms then return a.created_at_ms < b.created_at_ms end
    return a.id < b.id
  end)
  return rows, unreachable
end

---@param id string
---@return table?, string?
function M.find(id)
  local by_id, err = list_on(id:match("^(.*)/"))
  if not by_id then return nil, err end
  return by_id[id]
end

local LIVE = { busy = "running", idle = "idle", waiting = "waiting", completed = "completed", needs_attention = "blocked" }
function M.status(row)
  if row.live and row.live.headless then return LIVE[row.live.state] end
  local session = smelt.sessions.get(row.id)
  local jobs = session:submissions() or {}
  for _, job in ipairs(jobs) do
    if job.state == "running" or job.state == "preparing" then return "running" end
  end
  if jobs[1] then return status_of(session:receipt(jobs[1].submission):state()) end
  if row.live then return "queued" end
  -- A headless prompt starts a turn without a submission. Read all retained
  -- summaries (at most 128), oldest first, to find how the last one ended.
  local page = session:turns({ limit = 128 })
  local last = page and page.turns[#page.turns]
  if not last then return "failed" end
  return last.outcome == "complete" and "completed" or last.outcome
end

-- Cancel what it works on and what waits for it. Returns why it could not.
---@param id string
---@return string?
function M.stop(id)
  local session = smelt.sessions.get(id)
  local jobs, err = session:submissions()
  -- The newest first, so none of them starts once an older one ends.
  for _, job in ipairs(jobs or {}) do
    if PENDING[job.state] then
      local ok, refused = session:receipt(job.submission):cancel()
      if not ok then err = refused end
    end
  end
  return err
end

return M
