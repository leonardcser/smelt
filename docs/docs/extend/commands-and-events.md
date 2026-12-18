---
title: "Plugin commands, events and keymaps"
description: "Register slash commands, subscribe to events and signals, and bind keymaps from a smelt Lua plugin."
---

# Commands and events

## Slash commands

`smelt.cmd.register` adds a `/name` command. The handler receives everything
after `/name ` as a string (possibly empty).

```lua
smelt.cmd.register("ps", function(_arg)
  -- ...
end, {
  desc   = "manage background processes",
  busy   = "run",  -- run (default), reject, queue_request, or queue_command
  hidden = false,  -- hide from /help and the picker
})
```

Call another command with `smelt.cmd.run("name args")`. For prompt-template
commands that need no Lua, see [Custom commands](../customize/commands.md).

## Quit checks

If any check returns a reason, repeat `/quit` or `Ctrl+C` within three seconds
to quit. The built-in checks cover running commands (`processes`) and a
stashed prompt (`stash`).

```lua
smelt.quit_check("tests", function()
  if tests_running then return "tests running" end
end)
smelt.quit_check("stash", nil) -- quit without asking about a stash
```

## Events and signals

Use `smelt.events.on` for things that happen and `smelt.signal.on` for values
that change. Read the current value with `smelt.signal.get(name)`. Both
subscriptions return a handle. Call `:remove()` to unsubscribe.

| Kind   | Name                  | Payload                                                         | When                                                                                                |
| ------ | --------------------- | --------------------------------------------------------------- | --------------------------------------------------------------------------------------------------- |
| event  | `session_started`     | session id (string)                                             | A session was loaded                                                                                |
| event  | `turn_start`          | none                                                            | The agent started a turn                                                                            |
| event  | `turn_end`            | `{ cancelled, continuation_token?, error_kind?, retry_at_ms? }` | A turn finished or was interrupted                                                                  |
| event  | `tool_start`          | `{ tool, args }`                                                | A tool call began                                                                                   |
| event  | `tool_end`            | `{ tool, is_error, elapsed_ms }`                                | A tool call finished                                                                                |
| event  | `input_submit`        | submitted text                                                  | A non-empty input starts running                                                                    |
| event  | `prompt_submit`       | `{ kind, empty, modal }`                                        | The prompt accepts a message, even if it runs later                                                 |
| event  | `cwd_changed`         | `{ cwd, root, previous_root, cause }`                           | The session's directory changed                                                                     |
| signal | `mode`                | `"read"`, `"plan"`, `"write"`, `"yolo"`                         | The mode changed                                                                                    |
| signal | `agent_status`        | `"idle"`, `"working"`, `"blocked"`                              | The agent starts work, stops or waits for input                                                     |
| signal | `pending_interaction` | `"permission"`, `"question"`, `nil`                             | A dialog starts or stops waiting to open                                                            |
| signal | `cwd_root`            | canonical absolute path (string)                                | The workspace root changed: the Git worktree that contains the cwd, or the cwd outside a repository |

The `cause` of `cwd_changed` is `"move"` when you, the agent or a plugin moved
the session, `"restore"` when a loaded session brought back its directory, and
`"rename"` when the directory itself was renamed. `root` and `previous_root` are
`cwd_root` values and can be equal.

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
