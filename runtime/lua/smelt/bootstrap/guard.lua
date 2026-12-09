local internal = __smelt_internal

-- Guards capture the epochs of their scopes and let async callbacks cheaply
-- ignore stale completions once one of them changes.
if smelt.signal then
  local epoch_cells = {
    session = "session_epoch",
    history = "history_epoch",
    input = "input_epoch",
  }
  local latest_tokens = {}

  local function epoch_reader(scope)
    if scope == "turn" then
      if not (internal.work and internal.work._turn_epoch) then
        error('smelt.guard: the "turn" scope needs the TUI', 3)
      end
      return internal.work._turn_epoch
    end
    if type(scope) ~= "string" or scope == "" then
      error("smelt.guard: scopes must be non-empty strings", 3)
    end
    local name = epoch_cells[scope] or scope
    return function() return smelt.signal.get(name) end
  end

  --- Cancellation and supersession guard returned by `smelt.guard`.
  ---@class smelt.Guard
  ---@field alive fun(self:smelt.Guard):boolean Return true while every scope still has the epoch it had when the guard was made, and no newer guard took its `latest` key.
  ---@field latest fun(self:smelt.Guard,key:string):smelt.Guard Make this guard the newest request for `key`; older guards with the same key die. Returns the guard.
  ---Return a guard whose `:alive()` turns false once any of `scopes` changes,
  ---so a late async callback can skip its effect. `scopes` is one name or a
  ---list of names. `"turn"` (TUI only) dies when the active turn ends or is
  ---replaced, or work is cancelled. `"session"`, `"history"` and `"input"`
  ---die when the session, its history or the prompt input moves on. Any other
  ---name is a state signal that dies when its value changes. With no scopes
  ---the guard lives until a newer guard takes its `latest` key. APIs with a
  ---`guard` option, such as `smelt.engine.ask` and `smelt.session.checkpoint`,
  ---skip their effect once it is dead.
  ---@type fun(scopes: string|string[]?): smelt.Guard
  function smelt.guard(scopes)
    if type(scopes) == "string" then
      scopes = { scopes }
    elseif scopes ~= nil and type(scopes) ~= "table" then
      error("smelt.guard: scopes must be a string or a list of strings", 2)
    end
    local epochs = {}
    for i, scope in ipairs(scopes or {}) do
      local read = epoch_reader(scope)
      epochs[i] = { read = read, value = read() }
    end

    local latest_key, latest_token
    local guard = {}

    function guard:alive()
      if latest_key and latest_tokens[latest_key] ~= latest_token then return false end
      for _, epoch in ipairs(epochs) do
        if epoch.read() ~= epoch.value then return false end
      end
      return true
    end

    function guard:latest(key)
      latest_key = tostring(key)
      latest_token = {}
      latest_tokens[latest_key] = latest_token
      return self
    end

    return guard
  end
end

-- `smelt.engine.ask({ guard = ... })` suppresses stale callbacks centrally.
if smelt.engine and smelt.guard then
  internal.__raw_engine_ask = internal.__raw_engine_ask or smelt.engine.ask
  internal.__raw_engine_ask_inherited = internal.__raw_engine_ask_inherited or smelt.engine.ask_inherited
  local raw_engine_ask = internal.__raw_engine_ask
  local raw_engine_ask_inherited = internal.__raw_engine_ask_inherited

  local function guarded_ask(raw, spec)
    if type(spec) == "table" and spec.guard then
      local guard = spec.guard
      local wrapped = {}
      for k, v in pairs(spec) do
        if k ~= "guard" then wrapped[k] = v end
      end
      for _, name in ipairs({ "on_response", "on_delta", "on_draft_rejected" }) do
        local callback = spec[name]
        if type(callback) == "function" then
          wrapped[name] = function(...)
            if guard:alive() then
              return callback(...)
            end
          end
        end
      end
      spec = wrapped
    end
    return raw(spec)
  end

  ---@tier ui_host
  smelt.engine.ask = function(spec)
    return guarded_ask(raw_engine_ask, spec)
  end

  ---@tier ui_host
  smelt.engine.ask_inherited = function(spec)
    return guarded_ask(raw_engine_ask_inherited, spec)
  end
end
