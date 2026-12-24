-- The sessions that this one started, whether a plugin did it or a command of
-- its agent. Everything here waits, so call it in a task.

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

-- Every one, oldest first, as `{ id, title?, task?, mode?, created_at_ms,
-- updated_at_ms?, live? }`. `live` is its row in `smelt.sessions.live` while a
-- process runs it.
---@return table[]?, string?
function M.list()
  local me = smelt.session.id()
  local saved, err = smelt.sessions.list({ started_by = me })
  if not saved then return nil, err end
  local rows, by_id = {}, {}
  for _, row in ipairs(saved) do
    by_id[row.id] = {
      id = row.id, title = row.title, task = row.subtitle, mode = row.mode,
      created_at_ms = row.created_at_ms, updated_at_ms = row.updated_at_ms,
    }
  end
  for _, live in ipairs(smelt.sessions.live() or {}) do
    if live.started_by == me then
      local row = by_id[live.id] or { id = live.id, created_at_ms = live.created_at_ms }
      row.title, row.live = live.title or row.title, live
      by_id[live.id] = row
    end
  end
  for _, row in pairs(by_id) do rows[#rows + 1] = row end
  table.sort(rows, function(a, b)
    if a.created_at_ms ~= b.created_at_ms then return a.created_at_ms < b.created_at_ms end
    return a.id < b.id
  end)
  return rows
end

---@param id string
function M.find(id)
  for _, row in ipairs(M.list() or {}) do
    if row.id == id then return row end
  end
end

-- What it works on, else how its last work ended.
---@param id string
function M.status(id)
  local session = smelt.sessions.get(id)
  local jobs = session:submissions() or {}
  for _, job in ipairs(jobs) do
    if job.state == "running" or job.state == "preparing" then return "running" end
  end
  return jobs[1] and status_of(session:receipt(jobs[1].submission):state()) or "queued"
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
