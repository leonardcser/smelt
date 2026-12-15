local sqlite = __smelt_internal.sqlite

--- A SQLite connection. Operations except close yield and raise on error.
--- Use `local db <close> = smelt.sqlite.smelt()` for automatic cleanup.
--- Parameters are positional arrays of numbers, strings or booleans. Use
--- SQL `NULL` literals for nulls. NULL result fields are absent.
---@class smelt.sqlite.Database
---@field query fun(self: smelt.sqlite.Database, sql: string, params?: table): table[] Read rows keyed by unique column names (up to 10000 rows, 8 MiB).
---@field execute fun(self: smelt.sqlite.Database, sql: string, params?: table): integer Run one non-returning statement and return its change count.
---@field transaction fun(self: smelt.sqlite.Database, statements: table[]) Atomically execute an array of `{sql, params?}` pairs. Rolls back on error.
---@field close fun(self: smelt.sqlite.Database) Release the connection.
local Database = {}
Database.__index = Database
function Database:__close() self:close() end

local function open(path)
  local handle = smelt.task.external(function(id) sqlite.__open(id, path) end)
  return setmetatable({ handle = handle }, Database)
end

--- Open or create a SQLite database. Relative paths use the workspace directory.
--- Use `:memory:` for a temporary database. Call inside `smelt.spawn` or a tool.
---@type fun(path: string): smelt.sqlite.Database
function smelt.sqlite.open(path)
  assert(type(path) == 'string' and path ~= '', 'expected a database path')
  return open(path)
end

--- Open a read-only connection to smelt's public `usage` view. Columns:
--- timestamp_ms, model, calls, prompt_tokens, completion_tokens, cache_read_tokens,
--- cache_write_tokens, reasoning_tokens, cost_usd, provider (configured name),
--- session_id and background (1 for background calls, 0 for foreground). Unknown
--- attribution is NULL. Older calls are grouped by UTC day, provider, model,
--- session and background flag. Sum calls rather than counting rows. Yields.
---@type fun(): smelt.sqlite.Database
function smelt.sqlite.smelt() return open(nil) end

local function run(self, op, args)
  local handle = assert(self.handle, 'database closed')
  local cancel
  local ok, result = pcall(smelt.task.external, function(id) cancel = handle:run(id, op, args) end)
  if not ok then
    if cancel then cancel() end
    error(result, 0)
  end
  return result
end

function Database:query(sql, params) return run(self, 'query', {sql, params}) end
function Database:execute(sql, params) return run(self, 'execute', {sql, params}) end
function Database:transaction(statements) run(self, 'transaction', statements) end
function Database:close()
  if self.handle then self.handle:close() end
  self.handle = nil
end
