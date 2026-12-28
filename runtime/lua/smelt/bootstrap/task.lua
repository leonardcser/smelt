-- Task-yielding primitives: `smelt.sleep` and `smelt.task` external,
-- timeout, race and all. Autoloaded before user init.lua so all plugins see them.

local internal = __smelt_internal

-- Yieldable-context guard. `level = 3` so the error points at the caller's
-- caller (the user code), not this helper.
local function require_yieldable(name)
  if not coroutine.isyieldable() then
    error(name .. ": call from inside smelt.spawn(fn) or tool.execute", 3)
  end
end

internal.require_yieldable = require_yieldable

-- What a cancelled task's waits raise: the shape of every smelt error,
-- `{ kind, message }`, as a cancelled `smelt.engine.ask` reports it too.
-- Tell it from other errors with `err.kind == "cancelled"`.
local cancelled_mt = { __tostring = function(err) return err.message end }

-- Yield with a payload and raise the cancellation the host resumes with.
local function yield_with_cancel(payload)
  local result, err = coroutine.yield(payload)
  if err ~= nil then error(err, 0) end
  if type(result) == "table" and result.__cancelled then
    error(setmetatable({ kind = "cancelled", message = "cancelled" }, cancelled_mt), 0)
  end
  return result
end

-- Sleep for `ms` milliseconds. Must be called from inside `smelt.spawn(fn)`
-- or a `tool.execute`. Raises `{ kind = "cancelled" }` if the task is
-- cancelled while parked.
---@type fun(ms: integer): any
function smelt.sleep(ms)
  require_yieldable("smelt.sleep")
  return yield_with_cancel({ __yield = "sleep", ms = ms })
end

---@class smelt.task.ExternalOpts
---@field interactive? boolean The wait is on the user, such as a dialog: tool watchdog deadlines do not count that time.

--- Park until an outside completion arrives. `start(id)` runs first and kicks
--- off whatever later calls `smelt.task.resume(id, value)`; `external` then
--- returns that value. Raises `{ kind = "cancelled" }` if the task is
--- cancelled while parked.
---@type fun(start: fun(id: integer), opts?: smelt.task.ExternalOpts): any
function smelt.task.external(start, opts)
  require_yieldable("smelt.task.external")
  local interactive = internal.options("smelt.task.ExternalOpts", opts).interactive == true
  local id = internal.task.alloc()
  start(id)
  return yield_with_cancel({
    __yield = "external",
    id = id,
    pauses_deadline = interactive,
  })
end

-- Start host work with `start(...)`, an internal function returning the ID of
-- the wait, and park until it is done. Returns the value, or nil, an error and
-- its details, if any.
-- `name` is the public function to blame outside a task.
function internal.await(name, start, ...)
  require_yieldable(name)
  local result = yield_with_cancel({ __yield = "external", id = start(...) })
  if result.err ~= nil then return nil, result.err, result.details end
  return result.value, nil
end

-- Do host work off the main thread when the caller is a task that can yield,
-- with `start(id, ...)`, and with `inline(...)` otherwise. Both report
-- `{ value }` or `{ err }`. Returns the value, or nil and the error.
function internal.task.off_thread(inline, start, ...)
  local result
  if coroutine.isyieldable() and internal.task.in_task() then
    local args = table.pack(...)
    result = smelt.task.external(function(id) start(id, table.unpack(args, 1, args.n)) end)
  else
    result = inline(...)
  end
  if result.err ~= nil then return nil, result.err end
  return result.value, nil
end

-- Run `fn` with an `ms`-millisecond deadline. Returns `fn`'s result, or
-- `nil, "timeout"` if the deadline fires first; then `fn`'s coroutine is
-- cancelled, so its in-flight waits raise `{ kind = "cancelled" }` and it
-- unwinds. An
-- error in `fn` propagates. Must run inside a yielding context.
---@type fun(ms: integer, fn: fun(): any): any, string?
function smelt.task.timeout(ms, fn)
  require_yieldable("smelt.task.timeout")
  local payload = smelt.task.external(function(id)
    local timer_reg, task_reg
    local settled = false
    task_reg = smelt.spawn(function()
      local ok, value = pcall(fn)
      if settled then return end
      settled = true
      if timer_reg then timer_reg:remove() end
      smelt.task.resume(id, ok and { result = value } or { error = value })
    end)
    timer_reg = smelt.timer.after(ms, function()
      if settled then return end
      settled = true
      task_reg:remove()
      smelt.task.resume(id, { timeout = true })
    end)
  end)
  if payload.timeout then return nil, "timeout" end
  if payload.error ~= nil then error(payload.error, 0) end
  return payload.result
end

-- Run `fns` concurrently; first to return wins. Returns the winner's
-- `index, result`. All other branches are cancelled. An error in any
-- branch propagates after the others are cancelled. Must run inside a
-- yielding context.
---@type fun(...: fun(): any): integer, any
function smelt.task.race(...)
  require_yieldable("smelt.task.race")
  local fns = { ... }
  if #fns == 0 then error("smelt.task.race: requires at least one function", 2) end
  local payload = smelt.task.external(function(id)
    local regs = {}
    local settled = false
    for i, fn in ipairs(fns) do
      regs[i] = smelt.spawn(function()
        local ok, value = pcall(fn)
        if settled then return end
        settled = true
        for j, r in ipairs(regs) do
          if j ~= i and r then r:remove() end
        end
        smelt.task.resume(id, ok and { index = i, result = value } or { error = value })
      end)
    end
  end)
  if payload.error ~= nil then error(payload.error, 0) end
  return payload.index, payload.result
end

-- Run `fns` concurrently; wait for all to finish. Returns an array of
-- results in the same order as the input. Errors from any branch
-- propagate; the remaining branches still complete and their results
-- are discarded. Must run inside a yielding context.
---@type fun(...: fun(): any): any[]
function smelt.task.all(...)
  require_yieldable("smelt.task.all")
  local fns = { ... }
  if #fns == 0 then return {} end
  local results = {}
  local first_err
  local payload = smelt.task.external(function(id)
    local remaining = #fns
    for i, fn in ipairs(fns) do
      smelt.spawn(function()
        local ok, value = pcall(fn)
        if ok then
          results[i] = value
        else
          if first_err == nil then first_err = value end
        end
        remaining = remaining - 1
        if remaining == 0 then
          smelt.task.resume(id, { error = first_err })
        end
      end)
    end
  end)
  if payload.error ~= nil then error(payload.error, 0) end
  return results
end

-- Read a host event stream in a new task until it ends, and return the task.
-- `arm(id)` asks the host to resolve `id` with the next batch of events, or
-- nil at the end. `handle(event)` runs for each event in order; when it fails,
-- `log_name` is logged with `fields(event)` and the error, and reading goes on.
function internal.read_stream(arm, handle, log_name, fields)
  return internal.spawn_reader(function()
    while true do
      local events = smelt.task.external(arm)
      if events == nil then return end
      for _, event in ipairs(events) do
        local ok, err = pcall(handle, event)
        if not ok then
          local entry = fields(event)
          entry.error = tostring(err)
          smelt.log.error(log_name, entry)
        end
      end
    end
  end)
end
