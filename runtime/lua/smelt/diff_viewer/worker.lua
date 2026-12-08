-- Serial Git work of the /diff viewer. Jobs change the repository one at a
-- time, in the order the user asked for them. Each job took its target from
-- what the user saw when asking, so it does not depend on the jobs before it.
-- Once no job is left, one snapshot load shows their combined result. A
-- refresh asked for while work runs loads again after it.

local util = require("smelt.diff_viewer.util")

---@class smelt.diff_viewer.Job
---@field label string What the header says while the job runs, such as `staging`.
---@field verb string What failure messages call the job, such as `Stage`.
---@field run fun(): true?, string? Runs in a task: true, or nil and why.
---@field refs? boolean The job changes commits or refs, not only the working tree and index.
---@field failed? fun(err: string): boolean? Reports the job's own failure and returns true.
---@field merge? fun(next: smelt.diff_viewer.Job): smelt.diff_viewer.Job? One job that does this and `next`, queued after it.

---@class smelt.diff_viewer.Worker
local Worker = {}
Worker.__index = Worker

-- `o.load()` runs in a task and returns a snapshot, or nil and why.
-- `o.loaded(snapshot, err, refs)` shows a load's result; `refs` is true when
-- a job changed commits or refs since the previous load.
-- `o.failed(job, err, dropped)` reports a failed job and how many queued
-- jobs were dropped after it. A Lua error in showing a result has no job.
-- `o.changed()` runs whenever `label()` changes.
function Worker.new(o)
  return setmetatable({ o = o, queue = {}, task = util.slot(), want_load = false, refs = false }, Worker)
end

-- Queue `job`, merged into the last queued job when that one can take it.
---@param job smelt.diff_viewer.Job
function Worker:run(job)
  if self.closed then return end
  local queue = self.queue
  local tail = queue[#queue]
  local merged = tail and tail.merge and tail.merge(job)
  if merged then
    queue[#queue] = merged
    return
  end
  queue[#queue + 1] = job
  -- Behind a running task, the job shows in its label.
  if self.task:info() then self.o.changed() else self:pump() end
end

-- Load a fresh snapshot once the queued jobs finish.
function Worker:refresh()
  if self.closed then return end
  self.want_load = true
  self:pump()
end

-- What runs, such as `staging · 2 queued`, or nil when idle.
function Worker:label()
  local label = self.task:info()
  if not label then return nil end
  local queued = #self.queue
  return queued > 0 and (label .. " · " .. queued .. " queued") or label
end

function Worker:close()
  self.closed = true
  self.queue = {}
  self.task:cancel()
end

-- Run `work()` in a task labelled `label`, pass what it returns to `done`,
-- then start what comes next. A Lua error in `work` is its failure, as
-- `nil, err`; one in `done` is reported. Neither stops the queue.
function Worker:start(label, work, done)
  self.task:run(label, function()
    local ok, result, err = pcall(work)
    if ok then return result, err end
    return nil, tostring(result)
  end, function(result, err)
    local ok, bug = pcall(done, result, err)
    if not ok then self.o.failed(nil, tostring(bug), 0) end
    if self.closed then return end
    self:pump()
    -- A started task said so already.
    if not self.task:info() then self.o.changed() end
  end)
  self.o.changed()
end

-- Start the next job, else the load the finished jobs or a refresh asked for.
function Worker:pump()
  if self.closed or self.task:info() then return end
  local job = table.remove(self.queue, 1)
  if job then
    self:start(job.label, job.run, function(ok, err)
      self.want_load = true
      self.refs = self.refs or job.refs or false
      if ok then return end
      -- Queued jobs assumed this one would succeed.
      local dropped = #self.queue
      self.queue = {}
      self.o.failed(job, err, dropped)
    end)
  elseif self.want_load then
    self.want_load = false
    local refs = self.refs
    self.refs = false
    self:start(self.loaded_once and "refreshing" or "loading", self.o.load, function(snapshot, err)
      self.loaded_once = self.loaded_once or snapshot ~= nil
      self.o.loaded(snapshot, err, refs)
    end)
  end
end

return Worker
