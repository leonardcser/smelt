---
title: "Plugin commands, events and keymaps"
description: "Register slash commands, subscribe to events and signals, and bind keymaps from a smelt Lua plugin."
---

# Commands and events

## Slash commands

Register `/hello` by name, without the slash. Names can't be empty or contain
`/`, whitespace or NUL.

```lua
smelt.cmd.register("hello", function(ctx)
  smelt.notify.info("Hello, " .. (ctx.args[1] or "world"))
end, { desc = "Say hello" })
```

Type `/hello Ada Lovelace` or call `smelt.cmd.run("hello", { "Ada Lovelace" })`.
Both pass `"Ada Lovelace"` as `ctx.args[1]`.

Handlers take one `ctx` table instead of separate `text, args, flags, rest` arguments:

- `ctx.name` is the command name. `ctx.source` is `terminal`, `lua` or `control`.
- `ctx.text` is the original text after the command, or `nil` outside the terminal.
- Without a `spec`, `ctx.args` keeps terminal text as one argument and Lua or controller arguments separate.
- With a `spec`, the `smelt.cli` parser fills `ctx.args`, typed `ctx.flags` and `ctx.rest` (words after `--`). Missing collections are empty.

[Registration options](../reference/api/cmd.md):

- `busy` defaults to `"run"`. During a turn, `"reject"` blocks the command. `"queue_request"` and `"queue_command"` queue terminal input only. Lua and controllers need `"run"`.
- `hidden = true` hides the command from `/help` and the picker.
- `headless = true` allows use without a terminal. `control = true` allows [external calls](../guide/control.md). Set both for external calls to headless sessions.

For prompt templates without Lua, see [Custom commands](../customize/commands.md).

## Submit a turn or ask a side question

In a command handler or `smelt.spawn`, wait for your own result without
blocking the session:

```lua
smelt.cmd.register("review", function()
  local turn = assert(smelt.session.submit("Review the changes"))
  local risk = assert(smelt.session.ask("What's the biggest risk?"))
  smelt.notify.info(risk)
end, { desc = "Review changes and highlight risk", headless = true })
```

- `submit` queues literal text and returns `{ turn, text }` in terminals and persistent headless sessions. Tools can't call it. Cancelling the wait leaves the turn alone.
- On failure, `submit` returns `nil, message, details`. If the turn started, `details` includes `turn` and, when known, `kind` (such as `cancelled` or `rate_limited`) and `retry_at_ms` (Unix milliseconds). Otherwise `details` is `nil`.
- `ask` returns a private answer or `nil, err`. Like `/btw`, it uses the current context without running tools or adding to history.

### Path arguments

Set `complete` on `smelt.cmd.register` to suggest `file`, `dir` or `path`
(either kind). Keys are 1-based argument positions, skipping flags and their
values. For example, `complete = { [2] = "dir", rest = "path" }` completes the
second argument and each path after `--`. Labels in `spec.args` and `spec.rest`
are just help text.

```lua
smelt.cmd.register("inspect", function(ctx)
  if ctx.args[1] then smelt.notify.info(ctx.args[1]) end
end, { spec = { args = "SOURCE" }, complete = { "file" } })
```

For dynamic choices, use a function instead of a kind. It receives the query,
result limit and preceding positional arguments. Return a page such as
`{ items = { { label = "src/", path = "src" } } }`. An item's `insert_text`
overrides `path` for insertion.

`Tab` quotes paths for the command parser. With `raw = true`, the whole
argument is one path and spaces are inserted literally.

## Quit and unsaved work

If any check returns a reason, repeat `/quit` or `Ctrl+C` within three seconds
to quit. The built-in quit checks cover running commands (`processes`) and a
stashed prompt (`stash`).

```lua
smelt.quit_check("tests", function()
  if tests_running then return "tests running" end
end)
smelt.quit_check("stash", nil) -- quit without asking about a stash
```

Use `smelt.unsaved_check` for work your plugin would lose. A reason asks
before quitting too, and also stops Lua reloads, workspace changes and
restarts until the check clears; repeating the request does not override it.
The file editor registers one as `editor`.

```lua
smelt.unsaved_check("notes", function()
  if notes_dirty then return "unsaved notes" end
end)
```

## Events and signals

Use `smelt.events.on` for things that happen and `smelt.signal.on` for values
that change. Read the current value with `smelt.signal.get(name)`. Both
subscriptions return a handle. Call `:remove()` to unsubscribe.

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

The `cause` of `cwd_changed` is `"move"` when you, the agent or a plugin moved
the session, `"restore"` when a loaded session brought back its directory, and
`"rename"` when the directory itself was renamed. `root` and `previous_root` are
`cwd_root` values and can be equal.
For terminal, Lua and controller calls, `cmd_pre` and `cmd_post` receive the
command name just before and after the handler's first step. If it yields,
`cmd_post` fires at that pause, not on completion. Rejected calls fire neither.

`prompt_submit` fires once per message. `kind` is `"send"` (now), `"turn"`
(next turn) or `"request"` (steer). See the [event reference](../reference/api/events.md)
for timing and [Types](../reference/api/types.md) for all event and signal names.

```lua
smelt.events.on("turn_end", function(payload, name)
  if payload.cancelled then return end
  -- ...
end)

smelt.signal.on("mode", function(mode, previous, name)
  if mode == "plan" then activate() else deactivate() end
end)
```

Emit custom events with `smelt.events.emit("my_plugin:event", payload)`.
Declare signals with `smelt.signal.new("my_plugin:state", initial)` before
calling `set` or `on`. Signals reset on reload. Use [`smelt.state`](index.md#plugin-state)
to keep values across reloads.

## Keymaps

Use [global keymaps](../customize/appearance.md#keymaps) for shortcuts and
`win:key(chord, handler)` for window-local bindings. Window bindings return a
`Reg`. A shortcut can select behavior by focus:

```lua
smelt.keymap.set("n", "<C-y>", function()
  if smelt.focus() == "transcript" then
    smelt.transcript.loaded_text_expensive(function(text)
      smelt.clipboard.write(text)
    end)
  else
    smelt.clipboard.write(smelt.prompt.text())
  end
end)
```

Pass a callback to `loaded_text_expensive` and `loaded_blocks_expensive` when a
long session may need to load content first; without one they only see what is
already loaded.

See the [keymap reference](../reference/api/keymap.md) for handler context and
binding options.
