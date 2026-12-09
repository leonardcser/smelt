---
title: "Async tasks and I/O in plugins"
description: "Wait, sleep, spawn processes, search and watch files from a smelt Lua plugin with coroutines while the terminal UI keeps rendering."
---

# Tasks and I/O

Anything that waits (`smelt.sleep`, `dialog:wait()`, `picker:wait()`,
`smelt.tools.call`, `smelt.task.external`) must run in a coroutine. While it waits,
smelt keeps rendering and handling input.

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
