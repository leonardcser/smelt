---
title: "Plugin commands, events and keymaps"
description: "Register slash commands, subscribe to events and signals, and bind keymaps from a smelt Lua plugin."
---

# Commands and events

Add commands, react to what happens and bind keys.

## Slash commands

`smelt.cmd.register` adds a command. The handler gets one table, `ctx`:

```lua
smelt.cmd.register("hello", function(ctx)
  smelt.notify.info("Hello, " .. (ctx.args[1] or "world"))
end, { description = "Say hello" })
```

Type `/hello Ada Lovelace`, or run it from Lua with `smelt.cmd.run("hello", { "Ada Lovelace" })`.
Both pass `"Ada Lovelace"` as `ctx.args[1]`.

| Field               | Description                                                                        |
| ------------------- | ---------------------------------------------------------------------------------- |
| `ctx.args`          | The arguments. Without a `spec`, typed text is one argument.                       |
| `ctx.flags`         | The flags, with a `spec`                                                           |
| `ctx.rest`          | The words after `--`, with a `spec`                                                |
| `ctx.text`          | The text as typed, or `nil` outside the terminal                                   |
| `ctx.name`          | The name of the command                                                            |
| `ctx.source`        | `"terminal"`, `"lua"` or `"control"`                                               |

The [options](../reference/api/cmd.md) say when it can run:

- `busy` is `"run"` by default. During a turn, `"reject"` blocks the command, and `"queue_request"`
  and `"queue_command"` queue what you type. A `"queue_request"` command runs at once and its prompt
  waits. A `"queue_command"` command runs itself only when its turn comes. Lua and other programs
  need `"run"`.
- `home = "session"` runs it in the [session](index.md#the-session-and-its-uis) instead of the UI
  where it was typed, for a command that uses what the plugin keeps there.
- `hidden = true` hides it from `/help` and the picker.
- `headless = true` allows it in [headless runs](../guide/headless.md), and `control = true` from
  [other programs](../guide/control.md).

A command that only sends a prompt needs no Lua: see [Custom commands](../customize/commands.md).

### Ask the agent

In a command or `smelt.spawn`, start a turn and wait for its result:

```lua
smelt.cmd.register("review", function()
  local session = smelt.sessions.current()
  assert(assert(session:submit("Review the changes")):wait())
  local risk = assert(session:ask("What's the biggest risk?"))
  smelt.notify.info(risk)
end, { description = "Review changes and highlight risk", headless = true })
```

- `submit` sends a message and returns its receipt. `wait` returns `{ turn, text }` once the turn
  ends. Tools cannot call either. When you stop waiting, the turn goes on.
- If the turn fails, `wait` returns `nil, message, details`. Once it has started, `details` has `turn`
  and, when known, `kind`, such as `cancelled` or `rate_limited`, and `retry_at_ms`.
- `ask` is a side question, like `/btw`. It uses the conversation, but no tools, and is not saved.
- [Other sessions](async.md#work-with-other-sessions) have the same methods.

### Complete paths

With a `spec`, a command can suggest paths for its arguments. `complete` takes the position of
an argument, or `rest` for those after `--`. The kinds are `file`, `dir` and `path` for both:

```lua
smelt.cmd.register("inspect", function(ctx)
  if ctx.args[1] then smelt.notify.info(ctx.args[1]) end
end, { spec = { args = "SOURCE" }, complete = { "file" } })
```

- Flags and their values do not count as positions.
- For choices of your own, use a function instead of a kind. It gets the query, the number of
  results wanted and the arguments before it, and returns
  `{ items = { { label = "src/", path = "src" } } }`. `insert_text` in an item replaces `path`.
- `Tab` quotes a path with spaces. With `raw = true` in the `spec`, the whole text is one
  argument and stays as it is.

## Events and signals

An event is something that happens. A signal is a value that changes, and
`smelt.signal.get(name)` reads it. Listen with `on`, and call `:remove()` on what it
returns to stop:

```lua
smelt.events.on("turn_end", function(payload)
  if payload.cancelled then return end
  -- ...
end)

smelt.signal.on("mode", function(mode, previous)
  if mode == "plan" then activate() else deactivate() end
end)
```

| Kind   | Name                  | Payload                                                         | When                                                                                                       |
| ------ | --------------------- | --------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------- |
| event  | `session_started`     | session id (string)                                             | A session was loaded                                                                                       |
| event  | `turn_start`          | none                                                            | The agent started a turn                                                                                   |
| event  | `turn_end`            | `{ cancelled, continuation_token?, error_kind?, retry_at_ms? }` | A turn finished or was interrupted                                                                         |
| event  | `tool_start`          | `{ tool, args }`                                                | A tool call began                                                                                          |
| event  | `tool_end`            | `{ tool, args, is_error, elapsed_ms }`                          | A tool call finished                                                                                       |
| event  | `input_submit`        | submitted text                                                  | A non-empty input starts running                                                                           |
| event  | `prompt_submit`       | `{ kind, empty, modal }`                                        | The prompt accepts a message, even if it runs later                                                        |
| event  | `cwd_changed`         | `{ cwd, root, previous_root, cause }`                           | The session's directory changed                                                                            |
| signal | `mode`                | `"read"`, `"plan"`, `"write"`, `"yolo"`                         | The mode changed                                                                                           |
| signal | `agent_status`        | `"idle"`, `"working"`, `"blocked"`                              | The agent starts work, stops or waits for input                                                            |
| signal | `terminal_focused`    | boolean                                                         | The terminal, or its tmux pane with `focus-events on`, gained or lost focus. `true` until the first report |
| signal | `pending_interaction` | `"permission"`, `"question"`, `nil`                             | A dialog starts or stops waiting to open                                                                   |
| signal | `cwd_root`            | canonical absolute path (string)                                | The workspace root changed: the Git worktree that contains the cwd, or the cwd outside a repository        |

- The `cause` of `cwd_changed` is `"move"`, `"restore"` for a resumed session, or
  `"rename"` when the directory itself was renamed.
- `cmd_pre` and `cmd_post` get the name of a command before and after it runs. If its handler
  waits, `cmd_post` fires at the first wait, not at the end.
- The `kind` of `prompt_submit` is `"send"` for now, `"turn"` for the next turn or
  `"request"` to steer.

All names are in the reference, for [events](../reference/api/events.md#smelteventsname)
and [signals](../reference/api/signal.md#smeltsignalname).

For your own, call `smelt.events.emit("my_plugin:event", payload)`, or declare a signal
with `smelt.signal.new("my_plugin:state", initial)` before you `set` it. Signals start
over on reload. To keep a value, use [`smelt.state`](lifecycle.md#keep-state).

### Share a value with the UI

With `home = "session"`, the session writes a signal and every UI reads the same value, on any
machine. This counts turns in the session and shows the count in the UI:

```lua
smelt.signal.new("my_plugin:turns", 0, { home = "session" })

if smelt.frontend.runs_session() then
  smelt.events.on("turn_end", function()
    smelt.signal.set("my_plugin:turns", smelt.signal.get("my_plugin:turns") + 1)
  end)
end

if smelt.frontend.shows_ui() then
  smelt.signal.on("my_plugin:turns", function(turns) smelt.notify.info(turns .. " turns") end)
end
```

The value must be plain data. Setting it in the UI raises an error: let a command with
`home = "session"` do it.

## Keymaps

`smelt.keymap.set(mode, chord, handler)` binds a key everywhere, and
`win:key(chord, handler)` in one window. A key can do different things depending on
the focus:

```lua
smelt.keymap.set("n", "<C-y>", function()
  if smelt.focus() == "transcript" then
    smelt.clipboard.write(smelt.transcript.loaded_text())
  else
    smelt.clipboard.write(smelt.prompt.text())
  end
end)
```

The [keymap reference](../reference/api/keymap.md) has the options, and
[Keymaps](../customize/keymaps.md) how to rebind built-in keys.

## Ask before quitting

A quit check returns a reason to stay, and the user has to quit twice. smelt's own
checks are `processes` for running commands and `stash` for a stashed prompt:

```lua
smelt.quit_check("tests", function()
  if tests_running then return "tests running" end
end)
smelt.quit_check("stash", nil) -- quit without asking about a stash
```

For work your plugin would lose, use `smelt.unsaved_check`. It asks before quitting too, and
stops reloads, restarts and moves to another workspace for as long as it returns a reason:

```lua
smelt.unsaved_check("notes", function()
  if notes_dirty then return "unsaved notes" end
end)
```
