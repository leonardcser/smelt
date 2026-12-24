---
title: "Reload and state"
description: "What a smelt Lua plugin keeps across a reload: named windows, state, persistent data, and the ready and unload events."
---

# Reload and state

Saving a Lua file reloads your config while the session goes on. This page is about
what your plugin keeps.

## What a reload does

Starting smelt, `/reload` and changing the directory all run your whole config again
in a fresh Lua state. The old config stays until the new one has loaded without an
error, and then ends with everything it made: commands, keys, hooks, timers, tasks
and windows.

The [session and each UI](index.md#the-session-and-its-uis) do this on their own. A UI reloads as
soon as no dialog is open, and the session once its turn ends, or before the next model request
with `/reload now`.

So your files have two kinds of code:

- **At the top level, declare:** commands, keys, tools, settings, themes, windows,
  signals and hooks.
- **In a callback, act:** anything with an effect belongs in a command, a key or an
  event handler. The [API reference](../reference/api/index.md) marks such functions
  **Effect**. At the top level they raise
  `<api> is unavailable while loading a Lua candidate`.

[Reloading](../customize/index.md#reloading) has when it happens and what to do about
errors.

## Keep windows open

Give buffers, windows and overlays a `name`, and a reload hands them back with their
scroll, cursor, size and position. Unnamed ones close.

1. Remember in `smelt.state.get(name)` whether your window is open.
2. Open it again at the top level if it was.
3. Keep the handles themselves in local variables.

```lua
local state = smelt.state.get("my_plugin")

local function open()
  local buf = smelt.buf.new({ name = "my_plugin.buf" })
  local win = smelt.win.new(buf, { name = "my_plugin.win", surface = "readonly_text" })
  smelt.overlay.new({ name = "my_plugin.overlay", layout = smelt.ui.leaf(win) })
  state.is_open = true
end

if state.is_open then open() end
```

## Run code on start and exit

| Event    | When                                                     | `ctx.kind`                          |
| -------- | -------------------------------------------------------- | ----------------------------------- |
| `ready`  | After a start, reload or directory change                | `"launch"`, `"reload"` or `"cwd"`   |
| `unload` | Before a new config takes over, or after the UI closes   | `"reload"`, `"cwd"` or `"exit"`     |

On exit, `ctx.reason` is `"quit"`, `"restart"`, `"switch"` when the terminal goes on with another
session, or `"terminated"`, and `print` writes to the terminal. A reload that fails does not fire `unload`.

```lua
smelt.events.on("ready", function(ctx)
  if ctx.kind == "launch" then smelt.notify.info("hello") end
end)
```

Use `unload` to clean up what smelt cannot, such as files your plugin made. These
handlers cannot wait. In `unload`, new tasks and timers never run, and only
`smelt.state.persistent` still saves.

## Keep state

| To keep it...      | Use                                                              |
| ------------------ | ---------------------------------------------------------------- |
| Until smelt closes | `smelt.state.get("name")`, one in the session and one in each UI |
| For good           | `smelt.state.persistent("name")`                                 |

```lua
local s = smelt.state.get("my_plugin")
s.counter = (s.counter or 0) + 1
```

It holds plain data: booleans, numbers, strings and tables of them. Anything else,
such as a function or a window, is dropped on reload with a warning that names it. So
is a table stored in two places.

`smelt.state.persistent` saves to a JSON file in the
[state directory](../reference/storage.md), and every running smelt shares it:

```lua
local recent = smelt.state.persistent("recent_files")

local function opened(path)
  recent:set("last", path)
  recent:update("history", function(history)
    history = history or {}
    table.insert(history, path)
    return history
  end)
end

smelt.cmd.register("last-file", function()
  smelt.notify.info(recent:get("last") or "no file yet")
end)
```

- `get(key)` and `all()` read what any session last wrote. They return copies, so changing
  one saves nothing.
- `set(key, value)` saves one key. `nil` removes it.
- `update(key, fn)` changes a value based on the current one. If another session changed it
  meanwhile, `fn` runs again on the new value, so give it no side effects.
- `on_change(key, fn)` calls `fn(value)` each time any session changes the key, this one too.
  `:remove()` on what it returns stops it.

You can only write from a handler, such as `ready`, not while the module loads. Every read
opens the file, so do not read it while drawing. Keep values that must change together in one
key.
