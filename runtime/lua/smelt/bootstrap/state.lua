local internal = __smelt_internal

-- Per-name state. Two flavours:
--   smelt.state.get(name)         → plain-data table; survives /reload only.
--   smelt.state.persistent(name)  → JSON-backed wrapper; survives restart.
--
-- Ephemeral storage lives in the VM-private capability tree, where Rust
-- installs the slots carried from the previous generation before bootstrap
-- runs. Every slot carries over, whether or not this generation reads it.
internal.__state = internal.__state or {}
internal.__persistent_state = internal.__persistent_state or {}
local state = internal.__state
local persistent_state = internal.__persistent_state

-- Persistent wrapper: backed by JSON under
-- `$XDG_STATE_HOME/smelt/plugins/<name>.json`. Top-level writes are
-- debounced and auto-saved; nested mutations require an explicit
-- `s.save()` call. Reads pass through to the loaded table.
local function persistent_entry(name)
  local entry = persistent_state[name]
  if not entry then
    entry = { data = internal.state.__load(name), pending = nil, dirty = false }
    persistent_state[name] = entry
  end
  return entry
end

function __smelt_internal.__flush_persistent_state()
  local errors = {}
  for name, entry in pairs(persistent_state) do
    if entry.pending then entry.pending:remove(); entry.pending = nil end
    if entry.dirty then
      local ok, err = pcall(internal.state.__save, name, entry.data or {})
      if ok then
        entry.dirty = false
      else
        errors[#errors + 1] = tostring(err)
      end
    end
  end
  if #errors > 0 then error(table.concat(errors, "\n"), 2) end
end

-- Read every entry this generation has not written again, in place: the
-- generation it replaces saved after this one loaded.
function __smelt_internal.__reload_persistent_state()
  for name, entry in pairs(persistent_state) do
    if not entry.dirty then
      local data = entry.data
      for key in pairs(data) do data[key] = nil end
      for key, value in pairs(internal.state.__load(name)) do data[key] = value end
    end
  end
end

-- Return the JSON-backed state wrapper for `name`. Top-level assignments are
-- saved after `opts.debounce_ms` (100 ms by default). Call `state.save()` after
-- mutating nested values; `state.all` exposes the underlying table. Pending
-- top-level writes are also flushed during runtime teardown and reload.
---@type fun(name: string, opts: { debounce_ms: integer? }?): table
smelt.state.persistent = function(name, opts)
  opts = opts or {}
  local debounce_ms = opts.debounce_ms or 100
  local entry = persistent_entry(name)
  local data = entry.data
  local function flush()
    if entry.pending then entry.pending:remove(); entry.pending = nil end
    internal.state.__save(name, data)
    entry.dirty = false
  end
  local function schedule()
    entry.dirty = true
    if entry.pending then return end
    entry.pending = smelt.timer.after(debounce_ms, function()
      entry.pending = nil
      internal.state.__save(name, data)
      entry.dirty = false
    end)
  end
  return setmetatable({}, {
    __index = function(_, k)
      if k == "save" then return flush end
      if k == "all" then return data end
      return data[k]
    end,
    __newindex = function(_, k, v)
      data[k] = v
      schedule()
    end,
    __pairs = function() return pairs(data) end,
  })
end

-- Return the state table for `name`, which survives `/reload` but not
-- restart. Keep plain data in it: nil, booleans, numbers, strings, and tables
-- of them, each table stored in one place. Functions, userdata, tables with
-- metatables and tables stored twice stay behind on reload, and the reload
-- warns with their key paths.
---@type fun(name: string): table
function smelt.state.get(name)
  if type(name) ~= "string" or name == "" then
    error("smelt.state.get: name must be a non-empty string", 2)
  end
  local s = state[name]
  if not s then
    s = {}
    state[name] = s
  end
  return s
end
