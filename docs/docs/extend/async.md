---
title: "Async tasks and I/O in plugins"
description: "Wait, sleep, spawn processes, search and watch files from a smelt Lua plugin with coroutines while the terminal UI keeps rendering."
---

# Tasks and I/O

Anything that waits (`smelt.sleep`, `dialog:wait()`, `picker:wait()`,
`smelt.tools.call`, `smelt.task.external`) must run in a coroutine. While it waits,
smelt keeps rendering and handling input.

## Deliver a background event

In the TUI, `smelt.session.deliver` sends the model an event at the next
request boundary. If the agent is idle, it starts a turn. Until it joins,
it waits dimmed at the end of the transcript, with `pending = true` on its
renderer block. Call it from a hook or callback:

```lua
local ok, err = smelt.session.deliver({
  event = 'custom', topic = 'ci', label = 'Build complete', body = 'Tests passed',
})
if not ok then smelt.notify.warn(err) end
```

Use `topic` in transcript selectors, or reuse a [built-in event](../reference/api/session.md#smeltsessiondeliver).

## Query SQLite from a plugin

Use [`smelt.sqlite`](../reference/api/sqlite.md) inside a coroutine. Bind values
with `?` rather than interpolating strings. The read-only `usage` view works
in the TUI and headless mode. Sum `calls` because older rows can represent
multiple calls. Filter by the configured `provider` name, `session_id` or
`background` (0 or 1). Older records without attribution use SQL `NULL`.
Use UTC days for historical reports; today and yesterday retain call times.

```lua
smelt.spawn(function()
  local db <close> = smelt.sqlite.smelt()
  local rows = db:query([[
    SELECT model, SUM(calls) AS calls FROM usage
    WHERE provider = ? AND timestamp_ms >= ? GROUP BY model ORDER BY calls DESC
  ]], { 'ollama', smelt.time.now_ms() - 86400000 })
  for _, row in ipairs(rows) do
    smelt.notify.info(row.model .. ': ' .. row.calls .. ' calls')
  end
end)
```

For plugin-owned data, open a separate file. A transaction runs an array of
`{sql, params}` pairs as one batch. An error rolls the batch back and raises
in the calling coroutine. Use `pcall` to handle errors.

```lua
smelt.spawn(function()
  local db = smelt.sqlite.open(smelt.path.join(smelt.path.state_dir(), 'builds.db'))
  db:transaction({
    { 'CREATE TABLE IF NOT EXISTS builds (timestamp_ms INTEGER)' },
    { 'INSERT INTO builds VALUES (?)', { smelt.time.now_ms() } },
  })
  db:close()
end)
```

## Message other sessions

On Unix, `smelt.sessions` reaches the other live sessions of the same user.
A session accepts messages while its local control is on or after
`smelt.session.accept_messages(true)`:

```lua
smelt.events.on('ready', function() smelt.session.accept_messages(true) end)

smelt.cmd.register('announce', function(ctx)
  smelt.spawn(function()
    for _, row in ipairs(smelt.sessions.list() or {}) do
      if row.same_project and row.id ~= smelt.session.id() then
        smelt.sessions.message(row.id, smelt.session.id(), table.concat(ctx.args, ' '))
      end
    end
  end)
end)
```

The recipient's model reads a message as coming from another agent, not from
its user. The [peers plugin](bundled-plugins.md#peers) builds on this.

## Where you can wait

1. **Inside `tool.execute`**: plugin tools already run in a coroutine.
2. **Inside `smelt.spawn(fn)`**: start one yourself, for example from a command
   handler or a timer.

```lua
smelt.cmd.register("ps", function()
  smelt.spawn(function()
    local result = smelt.dialog.new({ ... }):wait()
    if result == "approve" then ... end
  end)
end)
```

Calling `smelt.sleep` outside a coroutine raises immediately.

`smelt.spawn` returns a `Reg`; `:remove()` cancels the coroutine, and any pending
wait raises `{ kind = "cancelled" }`. To manage several subscriptions as one, combine them:

```lua
return smelt.reg.compose(
  smelt.keymap.set("n", "<leader>x", handler),
  smelt.fs.watch(path, on_change),
  smelt.timer.every(1000, tick)
)
```

`smelt.reg.new(fn)` wraps any cleanup function as a `Reg`. To tell cancellation
from a real error after `pcall`, check its `kind`:

```lua
local ok, value = pcall(function()
  return smelt.process.run("slow-command", {})
end)
if not ok and type(value) == "table" and value.kind == "cancelled" then return end
if not ok then error(value, 0) end
```

## Errors

Invalid arguments and unavailable capabilities raise Lua errors. Fallible I/O
returns `(value, nil)` or `(nil, message)`. A process that exits non-zero is still
a normal result. Tool calls return `{ content, is_error, metadata? }`, because a
tool failure is something the model should see, not a Lua error.

## Timeouts and concurrency

`smelt.task.timeout`, `smelt.task.race` and `smelt.task.all` combine waits. They
must run in a coroutine.

```lua
-- Give up after a deadline.
local out, err = smelt.task.timeout(2000, function()
  return smelt.process.run("slow-command", {})
end)
if err == "timeout" then ... end

-- First to finish wins; the loser is cancelled.
local index, result = smelt.task.race(
  function() return smelt.fs.read("/etc/hostname") end,
  function() smelt.sleep(500); return "fallback" end
)

-- Wait for everything; results keep input order.
local results = smelt.task.all(
  function() return smelt.fs.read("a.txt") end,
  function() return smelt.fs.read("b.txt") end
)
```

An error inside any of them propagates to the caller, like a direct call.

`smelt.task.external(start, opts?)` waits for something outside the coroutine,
such as a callback API. It calls `start(id)`, then waits until some callback
calls `smelt.task.resume(id, value)`, and returns `value`. Pass
`{ interactive = true }` when the wait is on the user, so tool deadlines do not
count that time.

```lua
local answer = smelt.task.external(function(id)
  smelt.engine.ask({
    system = "Reply with a short file name.",
    question = "Name this file",
    on_response = function(response) smelt.task.resume(id, response) end,
  })
end)
```

## Files and processes

Every `smelt.fs` function waits off the main thread when it runs in a
coroutine, and runs inline elsewhere, such as while the config loads. So the
same call reads a small file at startup and a large one in a task without
blocking the UI. `smelt.process.run` waits without blocking and must run in a
coroutine.

```lua
smelt.spawn(function()
  local content, err = smelt.fs.read("/path/to/big.json")
  if not content then return smelt.notify.error(err) end
  smelt.fs.write("/tmp/out", transform(content))

  local out = smelt.process.run("git", { "rev-parse", "--show-toplevel" })
  if out and out.exit_code == 0 then print(out.stdout) end
end)
```

If the coroutine is cancelled, `process.run` stops the child process, and an
in-flight `smelt.fs` call finishes and its result is discarded.

## Long-lived processes

`smelt.process.spawn(cmd, args?, opts?)` starts a child that keeps running, such
as a language or completion server that talks over its stdin and stdout. It
returns at once, with a handle or `nil, err`. Write with `proc:write(data)`;
output reaches `opts.on_stdout` and `opts.on_stderr` as raw bytes in the order
they arrive, and `opts.on_exit` gets `{ code?, signal? }` last. A chunk can end
mid-message or mid-character, so buffer it and frame it yourself. Slow handlers
apply backpressure to the child's output pipes. `write` queues the whole message
or returns `false, err` if stdin is closed or the queue is full.

```lua
local proc = assert(smelt.process.spawn("my-server", { "--stdio" }, {
  on_stdout = function(data) buffer = buffer .. data end,
  on_exit = function(exit) smelt.log.info("server exited", exit) end,
}))
proc:write(request)
-- later: proc:remove()
```

Switching sessions keeps the child and its output handlers running. Tasks
started with `smelt.spawn` inside a handler still end when the session changes.
The handle is a `Reg`: `:remove()` kills the child and stops its handlers.
`/reload` and shutdown kill the children a generation started, so a plugin
starts its server again when it loads.

For a server that speaks JSON-RPC 2.0 with `Content-Length` framing, as
language servers do, `smelt.rpc.start` does the framing and bookkeeping:

```lua
local client = assert(smelt.rpc.start("my-server", { "--stdio" }, {
  on_notification = function(method, params) smelt.log.info(method, params) end,
  on_request = { ["workspace/configuration"] = function(params) return {} end },
  on_exit = function(exit, stderr) smelt.log.warn("server exited", exit) end,
}))
client:notify("initialized", {})
smelt.spawn(function()
  local result, err = client:request("shutdown")
end)
```

`client:request` waits for the answer, so call it from a task. The client is a
`Reg` too: `:remove()` kills the server and fails the requests still waiting.

`smelt.fs` and `smelt.process` are the only way to touch files and run
commands, and they resolve relative paths against the session directory. Lua's own file and process functions (`io.open`,
`io.lines`, `io.popen`, `os.remove`, `os.rename`, `os.tmpname` and the like)
are not available; `io.write` still prints to the terminal.

## Watching files

`smelt.fs.watch(path, handler, opts?)` calls `handler(event)` for each change
under `path`, where `event = { kind, detail?, paths }`.

- `kind`: `"create"`, `"modify"`, `"remove"`, `"rename"`, `"access"`, `"other"`
  or `"any"`.
- `detail`: a finer kind when available, for example `"file"` or `"folder"` for a
  create, `"from"`, `"to"` or `"both"` for a rename, `"data"` or `"metadata"` for
  a modify.
- `paths`: the affected paths.

Pass `recursive = false` to watch only direct children. It returns a `Reg`.

```lua
local reg = smelt.fs.watch(smelt.os.cwd(), function(ev)
  for _, p in ipairs(ev.paths) do
    smelt.log.info(ev.kind .. " " .. p)
  end
end)
-- later: reg:remove()
```
