---
title: "Async tasks and I/O in plugins"
description: "Wait, sleep, spawn processes, search and watch files from a smelt Lua plugin with coroutines while the terminal UI keeps rendering."
---

# Tasks and I/O

Wait for a dialog, a process or a file without blocking smelt. Anything that waits,
such as `smelt.sleep`, `dialog:wait()` or `smelt.process.run`, runs in a coroutine.

## Where you can wait

Tools already run in a coroutine. Anywhere else, such as in a command or a timer, start
one with `smelt.spawn`:

```lua
smelt.cmd.register("ps", function()
  smelt.spawn(function()
    local result = smelt.dialog.new({ ... }):wait()
    if result == "approve" then ... end
  end)
end)
```

### Cancel a task

`smelt.spawn` returns a `Reg`, and `:remove()` cancels the task. What it waits for then
raises `{ kind = "cancelled" }`, which you can tell from a real error:

```lua
local ok, value = pcall(function()
  return smelt.process.run("slow-command", {})
end)
if not ok and type(value) == "table" and value.kind == "cancelled" then return end
if not ok then error(value, 0) end
```

A UI that goes on to another session, such as with `/clear` or `/resume`, raises
`{ kind = "session_left" }` in tasks that wait for the one before. A task that ends with either
error is not reported.

To remove several things at once, combine them. `smelt.reg.new(fn)` turns any cleanup
function into a `Reg`:

```lua
return smelt.reg.compose(
  smelt.keymap.set("n", "<leader>x", handler),
  smelt.fs.watch(path, on_change),
  smelt.timer.every(1000, tick)
)
```

## Errors

- A wrong argument raises an error.
- Files, processes and other I/O return `nil, message` when they fail.
- A process that exits with an error code is a normal result: check `exit_code`.
- A tool call returns `{ content, is_error }`, so the model sees the failure.

## Timeouts and concurrency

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

### Wait for a callback

`smelt.task.external` calls your function with an `id`, then waits until something calls
`smelt.task.resume(id, value)`:

```lua
local turn = smelt.task.external(function(id)
  local ended
  ended = smelt.events.on("turn_end", function(event)
    ended:remove()
    smelt.task.resume(id, event)
  end)
end)
```

Pass `{ interactive = true }` when you wait for the user, so a tool's timeout does not
count that time.

## Files and processes

`smelt.fs` works anywhere, but only a coroutine keeps a large file from blocking the
screen. `smelt.process.run` needs a coroutine. Relative paths start at the session's
directory.

```lua
smelt.spawn(function()
  local content, err = smelt.fs.read("/path/to/big.json")
  if not content then return smelt.notify.error(err) end
  smelt.fs.write("/tmp/out", transform(content))

  local out = smelt.process.run("git", { "rev-parse", "--show-toplevel" })
  if out and out.exit_code == 0 then print(out.stdout) end
end)
```

Cancelling the task stops the process. Lua's own `io.open`, `io.popen`, `os.remove` and
the like are not available.

## Long-running processes

`smelt.process.spawn` starts a process that keeps running, such as a server that talks
over stdin and stdout. It returns a handle, or `nil, err`:

```lua
local proc = assert(smelt.process.spawn("my-server", { "--stdio" }, {
  on_stdout = function(data) buffer = buffer .. data end,
  on_exit = function(exit) smelt.log.info("server exited", exit) end,
}))
proc:write(request)
-- later: proc:remove()
```

- Output arrives as raw bytes, and a chunk can end in the middle of a message. Collect
  it in a buffer.
- `write` returns `false, err` when stdin is closed or the queue is full.
- The process outlives a change of session, but not a `/reload`. Start it again when
  your plugin loads.

For a server that speaks JSON-RPC, as language servers do, use `smelt.rpc.start`:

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

`client:request` waits for the answer, so call it from a task. `client:remove()` stops the
server.

## Watch files

`smelt.fs.watch` calls your function for each change below a path. `ev.kind` is
`"create"`, `"modify"`, `"remove"`, `"rename"`, `"access"`, `"other"` or `"any"`, and
`ev.paths` lists the files. Pass `recursive = false` for direct children only.

```lua
local reg = smelt.fs.watch(smelt.os.cwd(), function(ev)
  for _, p in ipairs(ev.paths) do
    smelt.log.info(ev.kind .. " " .. p)
  end
end)
-- later: reg:remove()
```

## Tell the agent something

`smelt.session.deliver` gives the agent a message with its next request, and starts a
turn if it is idle. Call it from a hook or a callback:

```lua
local ok, err = smelt.session.deliver({
  event = "custom", topic = "ci", label = "Build complete", body = "Tests passed",
})
if not ok then smelt.notify.warn(err) end
```

Use the `topic` to style it in the [transcript](transcript.md). It needs the terminal UI.
The [reference](../reference/api/session.md#smeltsessiondeliver) has the other events.

## Query SQLite

[`smelt.sqlite`](../reference/api/sqlite.md) reads smelt's own usage data. Pass values
with `?`, and add up `calls`, since one row can stand for several:

```lua
smelt.spawn(function()
  local db <close> = smelt.sqlite.smelt()
  local rows = db:query([[
    SELECT model, SUM(calls) AS calls FROM usage
    WHERE provider = ? AND timestamp_ms >= ? GROUP BY model ORDER BY calls DESC
  ]], { "ollama", smelt.time.now_ms() - 86400000 })
  for _, row in ipairs(rows) do
    smelt.notify.info(row.model .. ": " .. row.calls .. " calls")
  end
end)
```

You can also filter by `session_id` or `background` (0 or 1). Only today and yesterday
keep the time of each call; older rows are per UTC day.

Keep your own data in a file of your own. A transaction runs all its statements or, on
an error, none:

```lua
smelt.spawn(function()
  local db = smelt.sqlite.open(smelt.path.join(smelt.path.state_dir(), "builds.db"))
  db:transaction({
    { "CREATE TABLE IF NOT EXISTS builds (timestamp_ms INTEGER)" },
    { "INSERT INTO builds VALUES (?)", { smelt.time.now_ms() } },
  })
  db:close()
end)
```

## Work with other sessions

`smelt.sessions` gives you any session by its ID: this one, one that another process runs or
one that is only saved. All three have the same methods. The ID stays valid when the session
restarts.

Start a session in a process of its own, give it work and wait for the answer:

```lua
smelt.cmd.register("panel", function(ctx)
  smelt.spawn(function()
    local waits = {}
    for i, model in ipairs({ "anthropic/claude-opus-5-6", "openai/gpt-5.5" }) do
      local _, job = assert(smelt.sessions.start({
        task = table.concat(ctx.args, " "),
        mode = "read", model = model, unattended = true, idle_exit = 600,
      }))
      waits[i] = function() return assert(job:wait()).text end
    end
    for _, answer in ipairs(smelt.task.all(table.unpack(waits))) do smelt.notify.info(answer) end
  end)
end)
```

- **A started session belongs to nobody.** It outlives this process, and `/resume` lists it.
  With `idle_exit` it ends after that many seconds without work and without a terminal. Its answers stay readable, and
  `start({ resume = id })` continues it.
- **It never gets more access than you have.** Its mode defaults to yours, and you must be allowed
  to work in its directory and attached projects.
- **It waits when it needs someone.** With `unattended`, calls that need approval are denied
  instead, and the model can't ask questions. Without it, show the session with
  `smelt --resume` to answer, or name an `approver`.
- **It loads your config, with your plugins.** Pass `lua` to give it a role.
- **A job is a receipt.** `start` returns one for its `task`, and `submit` for later ones. `wait`
  and `state` work from any process, as often as you like. `cancel` never touches a later turn.
  Keep `job.id` and use `session:receipt(id)` to come back to it.
- **A `key` makes a retry safe.** Starting again with the same key continues the same session and
  gives it the task once, so a workflow that stopped halfway can run again from the top.
- **It remembers who started it.** `smelt.sessions.list({ started_by = smelt.session.id() })` lists
  yours, and `/subagents` shows their transcripts and how their work stands.

- **It can run on another machine.** `start({ host = "dev-vm", cwd = "~/api" })` runs it with the
  config and files of that one. Its ID then starts with `dev-vm/`, and `get`, `resume` and every
  method take it like any other. `list`, `live` and `search` take `host` too.

Reading never disturbs a session, so one can watch another without it knowing:

```lua
local page = smelt.sessions.get(id):messages({ limit = 50 })
```

What a tool or command spawns ends with it. Use a timer for work that must go on, such as
waiting for a job in the background:

```lua
smelt.timer.after(0, function()
  smelt.spawn(function() smelt.notify.info(job:wait().text) end)
end)
```

### Send messages

`submit` speaks as the user and needs [control](../guide/control.md) in the other
session. `message` speaks as an agent. A session also accepts messages after
`smelt.session.accept_messages(true)`:

```lua
smelt.events.on("ready", function() smelt.session.accept_messages(true) end)

smelt.cmd.register("announce", function(ctx)
  smelt.spawn(function()
    for _, row in ipairs(smelt.sessions.live() or {}) do
      if row.messages and row.same_project and row.id ~= smelt.session.id() then
        smelt.sessions.get(row.id):message(table.concat(ctx.args, " "))
      end
    end
  end)
end)
```

The [peers](bundled-plugins.md#peers) and [delegate](bundled-plugins.md#delegate) plugins are
built on this.
