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

-- Yield with a payload and unwrap cancellation uniformly. Internal to the
-- task primitives below - single source for the `__cancelled` check.
local function yield_with_cancel(payload)
  local result = coroutine.yield(payload)
  if type(result) == "table" and result.__cancelled then
    error("cancelled", 0)
  end
  return result
end

-- Check whether an error value represents a task or engine-ask cancellation.
-- Matches both the task-runtime `RuntimeError("cancelled")` shape and the
-- engine-ask `{ kind = "cancelled", message = "..." }` shape.
---@type fun(err: any): boolean
function smelt.task.is_cancelled(err)
  if type(err) == "table" and err.kind == "cancelled" then
    return true
  end
  if type(err) == "string" then
    local first = err:match("^([^\r\n]*)")
    return first == "cancelled"
  end
  return false
end

-- Sleep for `ms` milliseconds. Must be called from inside `smelt.spawn(fn)`
-- or a `tool.execute`. Raises `cancelled` if the task is cancelled while
-- parked.
---@type fun(ms: integer): any
function smelt.sleep(ms)
  require_yieldable("smelt.sleep")
  return yield_with_cancel({ __yield = "sleep", ms = ms })
end

-- Park the running task on `id` from `internal.task.alloc()` until
-- `smelt.task.resume(id, value)` fires, and return the value. For bundled
-- code whose id must exist before the wait starts; everything else uses
-- `smelt.task.external`.
function internal.task.wait(id, opts)
  require_yieldable("smelt.task.external")
  return yield_with_cancel({
    __yield = "external",
    id = id,
    pauses_deadline = opts ~= nil and opts.interactive == true,
  })
end

-- Park until an outside completion arrives. `start(id)` runs first and kicks
-- off whatever later calls `smelt.task.resume(id, value)`; `external` then
-- returns that value. Raises `cancelled` if the task is cancelled while
-- parked. Pass `{ interactive = true }` for waits on the user, such as
-- dialogs: tool watchdog deadlines do not count that time.
---@type fun(start: fun(id: integer), opts: { interactive: boolean? }?): any
function smelt.task.external(start, opts)
  require_yieldable("smelt.task.external")
  local id = internal.task.alloc()
  start(id)
  return internal.task.wait(id, opts)
end

-- Run `fn` with an `ms`-millisecond deadline. Returns `fn`'s result, or
-- `nil, "timeout"` if the deadline fires first; then `fn`'s coroutine is
-- cancelled, so its in-flight waits raise `cancelled` and it unwinds. An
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
