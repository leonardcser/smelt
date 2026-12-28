local internal = __smelt_internal
local home = internal.remote.home

-- Run a filesystem operation: off the main thread when the caller is a task
-- that can yield, inline otherwise. Returns the value, or nil and an error.
local function run(op, effect, args)
  local result
  if coroutine.isyieldable() and internal.task.in_task() then
    local start = effect and internal.fs.__start_effect or internal.fs.__start_query
    result = smelt.task.external(function(id) start(id, op, args) end)
  else
    result = (effect and internal.fs.__effect or internal.fs.__query)(op, args)
  end
  if result.err ~= nil then return nil, result.err end
  return result.value, nil
end

---@class smelt.fs.ReadOpts
---@field max_bytes? integer Read at most this many bytes, cut at a character boundary, and replace invalid UTF-8.

--- Read the text file at `path`. Without `opts.max_bytes`, a file that is not
--- UTF-8 fails. Returns the text, or `nil, err`.
---@type fun(path: string, opts?: smelt.fs.ReadOpts): string?, string?
function smelt.fs.read(path, opts)
  opts = internal.options("smelt.fs.ReadOpts", opts)
  return run("read", false, { path = path, opts = opts })
end
home("fs.read", "machine")

--- Describe the entry at `path`, following symlinks: `{ kind, size, mtime_ms }`
--- where `kind` is `"file"`, `"dir"` or `"other"` and `mtime_ms` is Unix
--- milliseconds. Returns `nil, err` when nothing is there, so
--- `smelt.fs.stat(path) ~= nil` tests existence.
---@type fun(path: string): { kind: "file"|"dir"|"other", size: integer, mtime_ms: integer }?, string?
function smelt.fs.stat(path)
  return run("stat", false, { path = path })
end
home("fs.stat", "machine")

--- List entries directly under `path` in no particular order, or return
--- `nil, err`. Each entry has its full path and kind, following symlinks.
---@type fun(path: string): { path: string, kind: "file"|"dir"|"other" }[]?, string?
function smelt.fs.read_dir(path)
  return run("read_dir", false, { path = path })
end
home("fs.read_dir", "machine")

---@class smelt.fs.GlobOpts
---@field limit? integer Most paths to return. Defaults to 200.
---@field max_scanned? integer Most entries to look at. Defaults to 100000.
---@field timeout_ms? integer Defaults to 30000.

--- Find paths matching `pattern` under `path` (default: the session
--- directory), honouring `.gitignore`, newest first. Returns
--- `{ paths, scanned, truncated, scan_limit_hit, timed_out }`, or `nil, err`.
--- Inside a tool call, `paths` leaves out the files the call may not read.
---@type fun(pattern: string, path: string?, opts?: smelt.fs.GlobOpts): { paths: string[], scanned: integer, truncated: boolean, scan_limit_hit: boolean, timed_out: boolean }?, string?
function smelt.fs.glob(pattern, path, opts)
  opts = internal.options("smelt.fs.GlobOpts", opts)
  return run("glob", false, { pattern = pattern, path = path, opts = opts })
end
home("fs.glob", "machine")

--- Write `contents` to the file at `path`, creating or replacing it. Returns
--- `true`, or `nil, err`. Raises in a module body, while the config loads.
---@type fun(path: string, contents: string): true?, string?
function smelt.fs.write(path, contents)
  return run("write", true, { path = path, contents = contents })
end
home("fs.write", "machine")

--- Create directory `path` and any missing parents. An existing directory is
--- not an error. Returns `true`, or `nil, err`. Raises in a module body.
---@type fun(path: string): true?, string?
function smelt.fs.mkdir(path)
  return run("mkdir", true, { path = path })
end
home("fs.mkdir", "machine")

---@class smelt.fs.RemoveOpts
---@field recursive? boolean Delete a directory and everything in it.

--- Delete the file, symlink or empty directory at `path`. Returns `true`, or
--- `nil, err`. Raises in a module body.
---@type fun(path: string, opts?: smelt.fs.RemoveOpts): true?, string?
function smelt.fs.remove(path, opts)
  opts = internal.options("smelt.fs.RemoveOpts", opts)
  return run("remove", true, { path = path, opts = opts })
end
home("fs.remove", "machine")

--- Rename or move `from` to `to`, replacing a file at `to`. Returns `true`,
--- or `nil, err`. Raises in a module body.
---@type fun(from: string, to: string): true?, string?
function smelt.fs.rename(from, to)
  return run("rename", true, { from = from, to = to })
end
home("fs.rename", "machine")

--- Copy the file `from` to `to`, replacing a file at `to`. Returns `true`,
--- or `nil, err`. Raises in a module body.
---@type fun(from: string, to: string): true?, string?
function smelt.fs.copy(from, to)
  return run("copy", true, { from = from, to = to })
end
home("fs.copy", "machine")

---@class smelt.fs.WatchOpts
---@field recursive? boolean Watch everything below `path`, not only the entries directly in it. Defaults to true.
---@field name? string Report only entries with this file name, also ones that do not exist yet.

--- Watch `path` for changes. Calls `handler(event)` for each event, where
--- `event = { kind, detail?, paths }`. `kind` is one of `"create" | "modify" | "remove" | "rename" | "access" | "other" | "any"`;
--- `detail` carries notify's sub-kind when one is reported (e.g. `kind = "create"` → `detail = "file" | "folder"`).
--- Returns a `Reg` whose `:remove()` stops the
--- watcher and cancels event delivery.
---@type fun(path: string, handler: fun(event: { kind: string, detail: string?, paths: string[] }), opts?: smelt.fs.WatchOpts): smelt.Reg
function smelt.fs.watch(path, handler, opts)
  if type(path) ~= "string" then
    error("smelt.fs.watch: path must be a string", 2)
  end
  if type(handler) ~= "function" then
    error("smelt.fs.watch: handler must be a function", 2)
  end
  opts = internal.options("smelt.fs.WatchOpts", opts)
  local watcher_id, err = internal.fs.__watch_register(path, opts)
  if not watcher_id then
    error("smelt.fs.watch: " .. tostring(err), 2)
  end
  local task = internal.read_stream(
    function(id) internal.fs.__watch_arm(watcher_id, id) end,
    handler,
    "fs.watch_handler_failed",
    function(ev) return { path = path, event = ev } end
  )
  return smelt.reg.compose(task, smelt.reg.new(function()
    internal.fs.__watch_stop(watcher_id)
  end))
end
home("fs.watch", "stays")
