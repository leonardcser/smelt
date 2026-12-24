local internal = __smelt_internal
local watch_file = smelt.fs.watch

-- Process-local state lives in the VM-private capability tree, where Rust
-- installs the slots carried from the previous generation before bootstrap
-- runs. Every slot carries over, whether or not this generation reads it.
internal.__state = internal.__state or {}
local state = internal.__state

local function check_name(name, api)
  if type(name) ~= "string" or name == "" then
    error(api .. ": name must be a non-empty string", 3)
  end
end

--- Named values on disk, shared by every running smelt. Each key is stored on
--- its own, so writing one never touches a key another process wrote. Values
--- are JSON data: booleans, numbers, strings and tables of them. Reads return
--- a copy of what was last written, by any process; changing it stores nothing.
--- Every read opens the file, so keep the value in a local on hot paths such
--- as paints. Writes are on disk when they return, and raise in a module body.
---@class smelt.state.Store
---@field get fun(self: smelt.state.Store, key: string): any Return the value of `key`, or nil.
---@field all fun(self: smelt.state.Store): table<string, any> Return every key and value.
---@field set fun(self: smelt.state.Store, key: string, value: any) Store `value` under `key`; nil removes the key.
---@field update fun(self: smelt.state.Store, key: string, fn: fun(current: any): any): any Replace the value of `key` with what `fn` returns for the current one, and return it. Atomic across processes: when another one writes `key` meanwhile, `fn` runs again on the new value, so keep it free of side effects.
---@field on_change fun(self: smelt.state.Store, key: string, fn: fun(value: any)): smelt.Reg Call `fn` with the value of `key` each time it changes, by any process, this one included. Changes in quick succession can arrive as one. Returns a `Reg` whose `:remove()` ends it.
local Store = {}
Store.__index = Store

function Store:get(key) return (internal.state.__get(self.name, key)) end

function Store:all() return internal.state.__all(self.name) end

function Store:set(key, value)
  self:update(key, function() return value end)
end

function Store:update(key, fn)
  while true do
    local current, revision = internal.state.__get(self.name, key)
    local value = fn(current)
    if internal.state.__replace(self.name, key, revision, value) then return value end
  end
end

function Store:on_change(key, fn)
  local revision
  local function check()
    local value, now = internal.state.__get(self.name, key)
    if now == revision then return end
    revision = now
    fn(value)
  end
  local dir, file = internal.state.__location(self.name)
  local watch = watch_file(dir, check, { recursive = false, name = file })
  -- Read after the watch started, so no change falls in between. In a module
  -- body it starts right before `ready`.
  revision = select(2, internal.state.__get(self.name, key))
  return smelt.reg.compose(watch, smelt.events.on("ready", check))
end

-- Return the store called `name`, kept in `plugins/<name>.json` in the state
-- directory. Use it for what must outlive the process or reach other running
-- sessions.
---@type fun(name: string): smelt.state.Store
function smelt.state.persistent(name)
  check_name(name, "smelt.state.persistent")
  return setmetatable({ name = name }, Store)
end

-- Return the state table for `name`, which survives `/reload` but not
-- restart. Keep plain data in it: nil, booleans, numbers, strings, and tables
-- of them, each table stored in one place. Functions, userdata, tables with
-- metatables and tables stored twice stay behind on reload, and the reload
-- warns with their key paths.
---@type fun(name: string): table
function smelt.state.get(name)
  check_name(name, "smelt.state.get")
  local s = state[name]
  if not s then
    s = {}
    state[name] = s
  end
  return s
end
