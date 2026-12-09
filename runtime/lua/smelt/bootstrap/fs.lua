local internal = __smelt_internal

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

--- Read the text file at `path`. `opts.max_bytes` reads at most that many
--- bytes, cut at a character boundary, and replaces invalid UTF-8; without
--- it, a file that is not UTF-8 fails. Returns the text, or `nil, err`.
---@type fun(path: string, opts: { max_bytes: integer? }?): string?, string?
function smelt.fs.read(path, opts)
  return run("read", false, { path = path, opts = opts })
end

--- Describe the entry at `path`, following symlinks: `{ kind, size, mtime_ms }`
--- where `kind` is `"file"`, `"dir"` or `"other"` and `mtime_ms` is Unix
--- milliseconds. Returns `nil, err` when nothing is there, so
--- `smelt.fs.stat(path) ~= nil` tests existence.
---@type fun(path: string): { kind: "file"|"dir"|"other", size: integer, mtime_ms: integer }?, string?
function smelt.fs.stat(path)
  return run("stat", false, { path = path })
end

--- List the full paths of the entries directly under directory `path`, in no
--- particular order. Returns the paths, or `nil, err`.
---@type fun(path: string): string[]?, string?
function smelt.fs.read_dir(path)
  return run("read_dir", false, { path = path })
end

--- Find paths matching `pattern` under `path` (default: the session
--- directory), honouring `.gitignore`, newest first. `opts` accepts `max`
--- (default 200), `max_scanned` (default 100000) and `timeout_ms` (default
--- 30000). Returns `{ paths, scanned, truncated, scan_limit_hit, timed_out }`,
--- or `nil, err`. Inside a tool call, `paths` leaves out the files the call
--- may not read.
---@type fun(pattern: string, path: string?, opts: { max: integer?, max_scanned: integer?, timeout_ms: integer? }?): { paths: string[], scanned: integer, truncated: boolean, scan_limit_hit: boolean, timed_out: boolean }?, string?
function smelt.fs.glob(pattern, path, opts)
  return run("glob", false, { pattern = pattern, path = path, opts = opts })
end

--- Write `contents` to the file at `path`, creating or replacing it. Returns
--- `true`, or `nil, err`. Raises in a module body, while the config loads.
---@type fun(path: string, contents: string): true?, string?
function smelt.fs.write(path, contents)
  return run("write", true, { path = path, contents = contents })
end

--- Create directory `path` and any missing parents. An existing directory is
--- not an error. Returns `true`, or `nil, err`. Raises in a module body.
---@type fun(path: string): true?, string?
function smelt.fs.mkdir(path)
  return run("mkdir", true, { path = path })
end

--- Delete the file, symlink or empty directory at `path`. With
--- `opts.recursive`, delete a directory and everything in it. Returns
--- `true`, or `nil, err`. Raises in a module body.
---@type fun(path: string, opts: { recursive: boolean? }?): true?, string?
function smelt.fs.remove(path, opts)
  return run("remove", true, { path = path, opts = opts })
end

--- Rename or move `from` to `to`, replacing a file at `to`. Returns `true`,
--- or `nil, err`. Raises in a module body.
---@type fun(from: string, to: string): true?, string?
function smelt.fs.rename(from, to)
  return run("rename", true, { from = from, to = to })
end

--- Copy the file `from` to `to`, replacing a file at `to`. Returns `true`,
--- or `nil, err`. Raises in a module body.
---@type fun(from: string, to: string): true?, string?
function smelt.fs.copy(from, to)
  return run("copy", true, { from = from, to = to })
end

-- Read `path` off the main thread with its modification time, for the file
-- tools' staleness tracking. Returns `content, nil, mtime_ms` or `nil, err`.
function internal.fs.read_tracked(path)
  local result = smelt.task.external(function(id) internal.fs.__start_read(id, path) end)
  if result.content ~= nil then return result.content, nil, result.mtime_ms end
  return nil, result.err
end

-- Classify the file at `path` off the main thread for the read tool:
-- `{ is_file, len, kind, mtime_ms }` with `kind` one of `"text"`, `"image"`,
-- `"pdf"` or `"binary"`, or `nil, err`.
function internal.fs.file_info(path)
  local result = smelt.task.external(function(id) internal.fs.__start_file_info(id, path) end)
  if result.err ~= nil then return nil, result.err end
  return result, nil
end

--- Watch `path` for changes. Calls `handler(event)` for each event, where
--- `event = { kind, detail?, paths }`. `kind` is one of `"create" | "modify" | "remove" | "rename" | "access" | "other" | "any"`;
--- `detail` carries notify's sub-kind when one is reported (e.g. `kind = "create"` → `detail = "file" | "folder"`).
--- `opts.recursive` defaults to true; set false to watch only the immediate
--- entries of a directory. Returns a `Reg` whose `:remove()` stops the
--- watcher and cancels event delivery.
---@type fun(path: string, handler: fun(event: { kind: string, detail: string?, paths: string[] }), opts: table?): smelt.Reg
function smelt.fs.watch(path, handler, opts)
  if type(path) ~= "string" then
    error("smelt.fs.watch: path must be a string", 2)
  end
  if type(handler) ~= "function" then
    error("smelt.fs.watch: handler must be a function", 2)
  end
  local watcher_id, err = internal.fs.__watch_register(path, opts or {})
  if not watcher_id then
    error("smelt.fs.watch: " .. tostring(err), 2)
  end
  local task = smelt.spawn(function()
    while true do
      local events = smelt.task.external(function(id)
        internal.fs.__watch_arm(watcher_id, id)
      end)
      if events == nil then return end
      for _, ev in ipairs(events) do
        local ok, perr = pcall(handler, ev)
        if not ok then
          smelt.log.error("fs.watch_handler_failed", {
            path = path,
            event = ev,
            error = tostring(perr),
          })
        end
      end
    end
  end)
  return smelt.reg.compose(task, smelt.reg.new(function()
    internal.fs.__watch_stop(watcher_id)
  end))
end
