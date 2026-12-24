---
title: Control protocol
description: JSON-RPC methods, notifications and errors for driving live smelt sessions from another program.
---

# Control protocol

`smelt control --stdio` serves every session of one user that has
[local control](../guide/control.md) on. No model, project config or terminal
is needed. Send one JSON-RPC 2.0 request per line and match replies by ID, not
order. Requests run side by side.

```json
{"jsonrpc":"2.0","id":1,"method":"initialize"}
{"jsonrpc":"2.0","id":2,"method":"sessions/list"}
{"jsonrpc":"2.0","id":3,"method":"sessions/send","params":{"session":"<id>","text":"Review the parser","wait":true}}
{"jsonrpc":"2.0","id":4,"method":"sessions/ask","params":{"session":"<id>","text":"What changed?"}}
```

`initialize` returns the protocol `version` (1), the `smelt` version and the
`methods` it serves, as names after `sessions/`. New methods, fields and events
can appear in any version. Ignore those you don't know.

`sessions/list` returns `{sessions, incompatible}`. `incompatible` has the
`pid`, `version` and `session` ID of each running smelt whose status this
version can't read, with or without control. Requests to it fail with
`unsupported`, except for [saved results](#saved-results). Restart it to run the installed version.

`session` is always the full session ID from `sessions/list`. It names the
conversation, not the process: it still works after the session restarts, and
fails with `unknown_session` while no controllable process has it open. The
methods that read [saved results](#saved-results) work without one.

To cancel a request, send the notification `$/cancelRequest` with its `id`.
The request answers with error `-32800`. This stops waiting. It doesn't undo
the operation or cancel a turn.

Keep stdin open. After EOF, smelt waits up to six seconds for replies, then
disconnects without cancelling work.

## Start a session

`sessions/start` starts one in a process of its own and answers
`{session, submission}` once it has its task. `submission` is absent without a
`task`. The session outlives the bridge. All parameters are optional:

| Parameter    | Meaning                                                                                                                     |
| ------------ | --------------------------------------------------------------------------------------------------------------------------- |
| `task`       | Its first prompt, or the next one with `resume`                                                                             |
| `key`        | Retry key. Starting again with it continues the same session and gives it `task` once. Not with `resume`.                   |
| `started_by` | ID of the session that starts it. A label: it also scopes `key`.                                                            |
| `resume`     | ID of a session to continue in its directory. Not with `cwd`. One that already runs stays as it is, whatever else you pass. |
| `cwd`        | Working directory. Defaults to that of the bridge.                                                                          |
| `model`      | Model key                                                                                                                   |
| `mode`       | Agent mode                                                                                                                  |
| `reasoning`  | Reasoning effort                                                                                                            |
| `approver`   | Hex public key that [signs approvals](#sign-a-decision)                                                                     |
| `unattended` | `true` denies calls that need approval, and the model can't ask questions. By default, the session waits for an answer.     |
| `idle_exit`  | Exit after this many seconds without work and without a terminal                                                            |
| `lua`        | Lua to run after the config. Sessions that it starts run it too.                                                            |

Cancelling the request before it answers ends the process.

## Subscriptions

`sessions/subscribe` answers `{subscription}`, the ID of the request that
opened it. A connection can hold several. Each notification carries its
`subscription`.

| Parameters                 | Notification       | Content                                                                    |
| -------------------------- | ------------------ | -------------------------------------------------------------------------- |
| None                       | `sessions/changed` | The result of `sessions/list`, first now, then after each change           |
| `session`                  | `sessions/changed` | Only that session. `sessions` is empty while it isn't running              |
| `session`, `events: true`  | `sessions/event`   | `session`, `turn`, `event` and its fields                                  |

`sessions/unsubscribe` takes `subscription`. `sessions/closed` reports that a
subscription ended, for example because the session switched conversations or
its process stopped.

Events are `started`, `text`, `draft_accepted`, `draft_rejected`,
`tool_started`, `tool_finished`, `usage`, `ended` and `lagged`. Text can be
speculative until `draft_accepted`. Events have no replay log: `lagged`
reports how many a slow reader `skipped`. After a gap, read `sessions/get` and
`sessions/turns`. An `ended` event is the same summary as a row there.

Session records include `pid`, `state`, `workspace`, `session` and:

- `activity`: `turn` (active ID or `null`), `queued`, `history_count`, `last_finished_turn` and `last_finished_at_ms`.
- `control`: `approvals` (whether an approver is configured) and `requests`, the IDs that wait for a decision.
- `window`: PID of the process whose terminal shows the session, or `null` in the background. It differs from `pid`, the session itself.
- `attachable`: Whether `smelt --resume <id>` can show the running session in another terminal.

## Methods

Every method here requires `session`.

| Method                              | Other parameters                                  | Result                                                                                       |
| ----------------------------------- | ------------------------------------------------- | -------------------------------------------------------------------------------------------- |
| `sessions/get`                      | None                                              | Live snapshot                                                                                |
| `sessions/messages`                 | Optional `limit` (default 20), `before`, `view`   | `{rows, before, skipped}` with `{role, text}` rows, oldest first                             |
| `sessions/last`                     | None                                              | String or `null`                                                                             |
| `sessions/ask`                      | `text`                                            | String                                                                                       |
| `sessions/send`                     | `text`, optional `wait` or `key`                  | `{accepted: true, submission, key?}`, or `{turn, text}` if `wait` is true                    |
| `sessions/message`                  | `from`, `text` (up to 4 KiB)                      | Accepted                                                                                     |
| `sessions/steer`                    | `turn`, `text`                                    | Accepted                                                                                     |
| `sessions/cancel`                   | `turn`                                            | Accepted                                                                                     |
| `sessions/submission`               | `submission`                                      | `state`: `queued`, `preparing`, `running`, `complete`, `failed` or `withdrawn`               |
| `sessions/submissions`              | None                                              | `{submission, key?, from?, state, turn}` rows, newest first                                  |
| `sessions/wait`                     | `submission`                                      | `{turn, text}` or an error                                                                   |
| `sessions/withdraw`                 | `submission`                                      | Accepted if withdrawn or cancellation requested                                              |
| `sessions/turns`                    | Optional `after` (0), `limit` (1-128, default 32) | `{turns, more, expired_through}`, oldest first                                               |
| `sessions/turn`                     | `turn`                                            | `turn`, `outcome`, `started_at_ms`, `finished_at_ms`, `text`, `text_omitted` and any `pause` |
| `sessions/models`                   | None                                              | Configured models, visibility, capabilities and pricing                                      |
| `sessions/providers`                | None                                              | Provider names, types, credential availability, usage support and known plans                |
| `sessions/modes`                    | None                                              | Registered modes with access and above-limit policy                                          |
| `sessions/permissions`              | None                                              | Projects, roots, directory grants, tool and path approvals                                   |
| `sessions/usage`                    | Optional `refresh` provider name                  | `tokens`, `cost_usd` and `accounts` with `fetched_at_ms` and `report`                        |
| `sessions/commands`                 | None                                              | Array of `{name, desc, args, spec?, busy, headless}`                                         |
| `sessions/requests`                 | None                                              | Requests that wait for a decision                                                            |
| `sessions/restart`, `sessions/stop` | None                                              | Accepted for graceful shutdown                                                               |

Accepted means `{"accepted":true}`.

`view` is `display` (default), `content` for user input as the model read it,
or `full`. Rows of the full view can have the role `tool` and add `reasoning`,
`tool_calls`, `tool_call_id` and `is_error`.

`outcome` is `complete`, `failed` or `cancelled`. `text` is `null` for turns
that didn't complete and replies without text. `text_omitted: true` means a
rewind removed the answer.

A `key` is 1-128 ASCII letters, digits, `_` or `-`, and can't be combined with
`wait`. The same key and text return the original acknowledgment without
queuing more work.

### Saved results

While nobody runs the session, `messages`, `last`, `turn`, `turns`,
`submission`, `submissions` and `wait` read what it saved. Cursors and IDs from
the live session stay valid. A turn whose process died is `failed`.

### Messages between agents

`sessions/send` speaks as the user. `sessions/message` speaks as the agent
named in `from`: the model reads the text in its running turn or in a new one,
and is told it doesn't come from its user. A session takes at most eight
messages a minute. Sessions with the
[peers plugin](../extend/bundled-plugins.md#peers) accept messages even while
control is off.

## Change a session

These methods return `{"accepted":true}`, or `{request, operation}` if an
approver must decide first:

| Method                                               | Other parameters                             |
| ---------------------------------------------------- | -------------------------------------------- |
| `sessions/set_model`                                 | `model` key                                  |
| `sessions/set_reasoning`                             | `effort` supported by that model             |
| `sessions/set_fast_mode`                             | boolean `enabled`                            |
| `sessions/set_mode`                                  | registered `mode` name                       |
| `sessions/attach_project`, `sessions/detach_project` | `path`                                       |
| `sessions/grant_directory`                           | `path`, `access` (`read` or `write`)         |
| `sessions/revoke_directory`                          | `path`                                       |
| `sessions/run`                                       | `command` name, optional string array `args` |
| `sessions/answer`                                    | `request`, boolean `allow`, hex `signature`  |

`sessions/run` never waits for an approver. A command that needs one fails and
names the method to call.

### Sign a decision

Sign these UTF-8 bytes with Ed25519, without a newline, and send the lowercase
hex signature to `sessions/answer`:

```text
smelt/approval/v1:<session>:<allow or deny>:<digest>
```

`<digest>` is the lowercase hex SHA-256 of the request exactly as
`sessions/requests` returned it, encoded as compact JSON with the keys of
every object sorted. A signature is therefore only valid for the arguments you
saw. Never send a private key over RPC.

## Errors

| `error.data.kind`     | Meaning                                                             |
| --------------------- | ------------------------------------------------------------------- |
| `unknown_session`     | No controllable process has this session open                       |
| `unsupported`         | The session runs a smelt version that can't take the request        |
| `stale_turn`          | The turn to steer or cancel no longer runs                          |
| `turn_running`        | The turn hasn't finished                                            |
| `turn_expired`        | The turn is older than the latest 128                               |
| `unknown_turn`        | The session never ran this turn                                     |
| `unknown_submission`  | The submission doesn't exist or its turn expired                    |
| `disconnected`        | The session's process ended before it answered                      |
| `submission_conflict` | The retry key was used with different text                          |
| `response_too_large`  | The encoded response exceeds the 16 MiB frame limit                 |

A failed or cancelled turn answers `wait` with an error whose `data` has
`turn`, a `kind` such as `cancelled` or `rate_limited` and, when known,
`retry_at_ms` (Unix milliseconds).

A session allows 12 concurrent waits, refreshes and event streams, and a
connection 60, leaving room for approvals and cancellation. A side question
counts until it finishes, even after disconnect.
