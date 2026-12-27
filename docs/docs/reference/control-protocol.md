---
title: Control protocol
description: JSON-RPC methods, notifications and errors for driving live smelt sessions from another program.
---

# Control protocol

`smelt control --stdio` serves the sessions of one user. Work and reading need
[control](../guide/control.md) on in the session. No model, project config or
terminal is needed. Send one JSON-RPC 2.0 request per line and match replies by ID, not
order. Requests run side by side.

```json
{"jsonrpc":"2.0","id":1,"method":"initialize"}
{"jsonrpc":"2.0","id":2,"method":"sessions/list"}
{"jsonrpc":"2.0","id":3,"method":"sessions/send","params":{"session":"<id>","text":"Review the parser"}}
{"jsonrpc":"2.0","id":4,"method":"sessions/ask","params":{"session":"<id>","text":"What changed?"}}
```

`initialize` returns the protocol `version` (1), the `smelt` version and the
`methods` it serves, as names after `sessions/`. New methods, fields and events
can appear in any version. Ignore those you don't know.

### Long answers

A frame can be up to 16 MiB, and a long one holds up those behind it. Send
`"params":{"joins_pieces":true}` with `initialize` to get long frames in pieces instead, with other
frames in between. Each piece is a line of its own:

```text
~7+{"jsonrpc":"2.0","id":3,"result":{"sess
~7.ions":[]}}
```

The number tells frames apart. After `+` more pieces follow, `.` is the last one, and `-` means the
rest never comes. Join the bytes after the mark as they are: a piece can end inside a character.
Confirm every piece with its size in bytes, without the number and mark, or the host stops sending
pieces after 256 KiB:

```json
{"jsonrpc":"2.0","method":"$/received","params":{"bytes":42}}
```

`sessions/list` returns `{sessions, incompatible}` with every running session,
whatever it accepts. `incompatible` has the `pid`, `version` and `session` ID of each running smelt whose status this
version can't read, with or without control. Requests to it fail with
`unsupported`, except for [saved results](#saved-results). Restart it to run the installed version.

`session` is always the full session ID from `sessions/list`. It names the
conversation, not the process: it still works after the session restarts, and
fails with `not_running` while no process has it open. The
methods that read [saved results](#saved-results) work without one.

## Other machines

Every method and subscription takes `host`, a machine that this one reaches as
`ssh <host>`. `a/b` is the machine that `a` calls `b`. IDs in the answer are as
that machine names them, without `host`. If it can't be reached, the request
fails with what `ssh` printed.

A machine that [shares its sessions](../guide/control.md#let-another-machine-reach-yours)
is found by the name it chose, for `sessions/list` and `sessions/message` only.
Other methods reach the machine that `ssh` knows by that name.

Any request about a session also takes `caller`, the ID of the session that
asks. It is only a label.

## Find a session

| Method            | Parameters            | Result                                                                                                                                |
| ----------------- | --------------------- | ------------------------------------------------------------------------------------------------------------------------------------- |
| `sessions/list`   | None                  | `{sessions, incompatible}`: what runs                                                                                                 |
| `sessions/find`   | `session`             | `{session}`: the full ID for one cut to 8 or more characters, running or saved                                                        |
| `sessions/saved`  | Optional `started_by` | `{sessions}`: saved ones, newest first, or only those that this session started. `ended` tells [how each ended](#how-a-session-ended) |
| `sessions/search` | `text`                | `{matches}`: `{session, history_index, user_match}` for each saved session whose conversation has it                                  |

## Usage

`sessions/usage_totals` adds up what every session of the machine used, deleted
ones included, and answers `{totals}`, oldest first. All parameters are
optional:

| Parameter  | Meaning                                                                             |
| ---------- | ----------------------------------------------------------------------------------- |
| `since_ms` | Leave out calls before this time                                                    |
| `until_ms` | Leave out calls from this time on                                                   |
| `by`       | What to tell apart: any of `hour`, `day`, `provider`, `model`, `project`, `session` |

Without `by`, the answer is one total. Each total has `calls`,
`prompt_tokens`, `completion_tokens`, `cache_read_tokens`,
`cache_write_tokens`, `reasoning_tokens` and `cost_usd`, which is `null` when
no call has a price. It also has what `by` asked for: `provider`, `model`,
`project`, `session` and `start_ms`, when its hour or day starts. Others are
`null`. Days are in UTC, and calls before yesterday may count as made in the
first hour of their day. Add up days for weeks and months.

## Requests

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
| `cwd`        | Working directory. Defaults to that of the bridge, which a relative one starts from. `~` is the home directory.             |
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
| `session`, `updates: true` | `sessions/update`  | `update`: [all the session shows](#show-a-session), then every change      |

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
- `windows`: PIDs of the processes on its machine whose terminals show the session, the latest last. Empty in the background. They differ from `pid`, the session itself.
- `attachable`: Whether `smelt --resume <id>` can show the running session in another terminal. Missing if the session runs a smelt from before that was possible.
- `ending`: `true` while the process saves what is left and exits. Absent otherwise.

## Methods

Every method here requires `session`.

| Method                 | Other parameters                                         | Result                                                                                       |
| ---------------------- | -------------------------------------------------------- | -------------------------------------------------------------------------------------------- |
| `sessions/get`         | None                                                     | Live snapshot                                                                                |
| `sessions/messages`    | Optional `limit` (default 20), `before`, `view`          | `{rows, before, skipped}` with `{role, text}` rows, oldest first                             |
| `sessions/last`        | None                                                     | String or `null`                                                                             |
| `sessions/ask`         | `text`                                                   | String                                                                                       |
| `sessions/send`        | `text`, optional `images`, `key`                         | `{accepted: true, submission, key?}`. Pass `submission` to `sessions/wait` for the answer    |
| `sessions/message`     | `from`, `text` (up to 4 KiB)                             | Accepted                                                                                     |
| `sessions/steer`       | `turn`, `text`                                           | Accepted                                                                                     |
| `sessions/cancel`      | `turn`                                                   | Accepted                                                                                     |
| `sessions/submission`  | `submission`                                             | `state`: `queued`, `preparing`, `running`, `complete`, `failed` or `withdrawn`               |
| `sessions/submissions` | None                                                     | `{submission, key?, from?, state, turn}` rows, newest first                                  |
| `sessions/wait`        | `submission`                                             | `{turn, text}` or an error                                                                   |
| `sessions/withdraw`    | `submission`                                             | Accepted if withdrawn or cancellation requested                                              |
| `sessions/turns`       | Optional `after` (0), `limit` (1-128, default 32)        | `{turns, more, expired_through}`, oldest first                                               |
| `sessions/turn`        | `turn`                                                   | `turn`, `outcome`, `started_at_ms`, `finished_at_ms`, `text`, `text_omitted` and any `pause` |
| `sessions/find_entry`  | `text`, `from`, `until`, optional `included`, `backward` | `{entry}` or `{entry: null}`. See [Search the transcript](#search-the-transcript)            |
| `sessions/models`      | None                                                     | Configured models, visibility, capabilities and pricing                                      |
| `sessions/providers`   | None                                                     | Provider names, types, credential availability, usage support and known plans                |
| `sessions/modes`       | None                                                     | Registered modes with access and above-limit policy                                          |
| `sessions/permissions` | None                                                     | Projects, roots, directory grants, tool and path approvals                                   |
| `sessions/usage`       | Optional `refresh` provider name                         | `tokens`, `cost_usd` and `accounts` with `fetched_at_ms` and `report`                        |
| `sessions/commands`    | None                                                     | Array of `{name, desc, args, spec?, busy, busy_varies?, headless}`                           |
| `sessions/requests`    | None                                                     | Requests that wait for a decision                                                            |
| `sessions/restart`     | None                                                     | Accepted if idle                                                                             |
| `sessions/stop`        | Optional `now` to end running work too                   | Accepted if idle or `now`                                                                    |

Accepted means `{"accepted":true}`.

`images` is a list of `{label, url, at?}` with a `data:` URL each. The text names an
image where it belongs, as `[label]`, and `at` is where that starts in the text, in
bytes. Without it, the image takes the first free `[label]`.

`view` is `display` (default), `content` for user input as the model read it,
or `full`. Rows of the full view can have the role `tool` and add `reasoning`,
`tool_calls`, `tool_call_id` and `is_error`.

`outcome` is `complete`, `failed` or `cancelled`. `text` is `null` for turns
that didn't complete and replies without text. `text_omitted: true` means a
rewind removed the answer.

A `key` is 1-128 ASCII letters, digits, `_` or `-`. The same key and text
return the original acknowledgment without queuing more work.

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

## Show a session

A UI subscribes with `updates: true`. This works for every running session of
your account, also with control off. The first update has all the session shows,
and each later one what changed. A slow reader gets fewer, larger updates, which
always bring it to the current state. Of the `events` it gets the latest 64.

```json
{"jsonrpc":"2.0","id":7,"method":"sessions/subscribe","params":{"session":"<id>","updates":true}}
{"jsonrpc":"2.0","method":"sessions/update","params":{"subscription":7,"update":{
  "cursor":"9c1e….41.3.1207",
  "parts":{"queue":[]},
  "transcript":{"records":812,"changes":[
    {"op":"append","id":812,"path":"/block/Text/content","at":40,"text":"…"}]}}}}
```

| Parameter | Meaning                                                                                                                                                                                                                                                                    |
| --------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `since`   | The last `cursor` you got. You get only what came after it, also on a new connection.                                                                                                                                                                                      |
| `before`  | An entry ID. The first update also has the entries before it, in `page`.                                                                                                                                                                                                   |
| `after`   | The same for the entries after it                                                                                                                                                                                                                                          |
| `at`      | The same for the entries around a [place](#read-more-of-the-transcript)                                                                                                                                                                                                    |
| `agent`   | `{session, since?}` of an agent that works for the session. Updates have its transcript too, in `agent`.                                                                                                                                                                   |
| `viewer`  | `{id, focused, holds?, pid?, preview?}` if a person looks at your UI. An attended session stays for as long as one shows it. With `preview`, it counts only while focused or while it `holds` something. `holds` says what ending the session would lose, such as a draft. |

An update has these fields. All but `cursor` can be absent:

| Field        | Meaning                                                                                                                                                                                           |
| ------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `cursor`     | Names what you have seen. Opaque.                                                                                                                                                                 |
| `reset`      | Forget everything before you apply this update                                                                                                                                                    |
| `changed`    | The `key` of your last [action](#act-as-the-user) that this update shows. Every action with a `key` that the session did brings an update, also if nothing else changed.                          |
| `parts`      | The small documents that changed, each whole                                                                                                                                                      |
| `events`     | What happened, as `{name, payload}`, such as `turn_end` or `notice`. Changes nothing by itself. A `reset` only has what happened before anyone followed.                                          |
| `transcript` | `records`, the number of saved entries, and `changes`                                                                                                                                             |
| `page`       | [Entries that you asked for](#read-more-of-the-transcript). With `reset` it has no entries, only the `prompt` above the ones you got. If it is missing with `reset`, ask with `sessions/earlier`. |
| `unread`     | `true` if the entries you asked for can't be read now. The session tries again, and they follow in `page`.                                                                                        |
| `agent`      | `{session, cursor, reset?, transcript}` of the agent that you watch. It has a cursor of its own.                                                                                                  |
| `moved`      | `{session}`: the user [went on to another session](#when-the-user-moves-on).                                                                                                                      |
| `ended`      | `{restarts?, code, message?, ending?}`: the process ends. If it `restarts`, updates go on by themselves, else `ending` tells [how it ended](#how-a-session-ended).                                |

| Part                                       | Content                                                                                                                                                                          |
| ------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `status`                                   | The same as `sessions/get`                                                                                                                                                       |
| `info`                                     | What `smelt.session.info()` returns there                                                                                                                                        |
| `work`                                     | What the agent does now, and since when                                                                                                                                          |
| `turn`                                     | `turn_active`, `pause` if the last turn stopped early, and `queues`, which tells whether `messages` and `commands` wait if they are sent now, and whether `steers` join the turn |
| `requests`                                 | What waits for the user                                                                                                                                                          |
| `queue`                                    | Input that waits, as `{stage, text, sent_at_ms}`                                                                                                                                 |
| `signals`                                  | Values that plugins share with every UI, by name                                                                                                                                 |
| `model.*`, `mcp.status`, `process.list`, … | What a Lua function of that name returns there. A UI that runs Lua answers its plugins with them.                                                                                |
| `commands`                                 | The same as `sessions/commands`                                                                                                                                                  |

The transcript is a list of entries `{id, kind, streaming?, saved, waiting?, history?, block, tool?}`.
IDs never change. An entry that is `waiting` is a note that the model did not get yet, and stays last until then. `block` is the content, such as `{"Text":{"content":"…"}}`, and `tool` the status and output of a
call. Kinds are `user`, `assistant`, `thinking`, `code`, `tool`, `exec`, `delivery`,
`compacted` and `mode`. The changes, by `op`:

| `op`        | Fields                                                                         |
| ----------- | ------------------------------------------------------------------------------ |
| `insert`    | `entry`, behind the entry `after`, or first without it                         |
| `put`       | `entry` replaces the one with the same ID                                      |
| `append`    | `text` for the string at the JSON pointer `path`, which is `at` bytes long now |
| `streaming` | Whether more text may follow in `id`                                           |
| `remove`    | `id`                                                                           |

The first update has the end of a long transcript. Ignore changes to entries
you don't have. If `append` doesn't fit, or changes remove all that you have of a longer
transcript, subscribe again without `since`.

### Read more of the transcript

Ask with `sessions/earlier`, `sessions/later` or `sessions/at`, one at a time: a new request
replaces one that waits. The answer is the `page` of an update, whose other changes come first:

| Field                   | Meaning                                                                                       |
| ----------------------- | --------------------------------------------------------------------------------------------- |
| `before`, `after`, `at` | What you asked for                                                                            |
| `entries`               | The entries, oldest first, without gaps                                                       |
| `first`                 | The number of saved entries before them. Missing if the transcript has no entry with that ID. |
| `end`                   | `true` if the transcript ends with them                                                       |
| `prompt`                | `{id, text}`, the user's last message before them. Not with `after`.                          |

A place is `"start"`, `"end"`, `{"entry": <id>}`, or `{"record": <n>}`, behind `n` saved entries.
Its page has some entries on both sides. They don't have to touch the ones you have, so forget
those. From then on, also ignore new entries behind one you don't have, until a page had `end`.

### Search the transcript

`sessions/find_entry` looks for `text` in all entries, also those you don't have, and returns the ID
of the next one that may show it. Then ask for that entry with `sessions/at`.

| Parameter  | Meaning                                                                                                                                              |
| ---------- | ---------------------------------------------------------------------------------------------------------------------------------------------------- |
| `from`     | The search starts next to this entry and goes on around the end of the transcript                                                                    |
| `included` | Optional: `true` starts with that entry instead                                                                                                      |
| `until`    | The last entry it looks at. The same as `from` searches all of them.                                                                                 |
| `backward` | Optional: `true` searches toward the start                                                                                                           |

The session doesn't know what your UI hides or how it words a tool call. If the entry doesn't
show the text after all, search on from there.

### While you show it

These take the `subscription`. They reach the session in the order you send them, on the
connection that shows it:

| Method                | Parameters                           | Effect                                                                                           |
| --------------------- | ------------------------------------ | ------------------------------------------------------------------------------------------------ |
| `sessions/act`        | `subscription`, `action`, `key?`     | [Act as the user](#act-as-the-user)                                                              |
| `sessions/earlier`    | `subscription`, `before`, `through?` | An update brings the entries before that one, or all back to `through`, as far as one update can |
| `sessions/later`      | `subscription`, `after`              | An update brings the entries after that one                                                      |
| `sessions/at`         | `subscription`, `at`                 | An update brings the entries around a place                                                      |
| `sessions/watch`      | `subscription`, `agent?`             | Updates have the transcript of the agent with that session, or of none                           |
| `sessions/start_over` | `subscription`                       | The next update has everything again, with `reset`                                               |

An answer comes after an update that shows what the request did. Answers to several requests can
come in any order.

### Call a function with callbacks

A `call` on the connection that shows the session can take callbacks. Write each as
`{"$callback": n}` in `args`, with a number of your own. What the function passes to one arrives
before the result:

```json
{"jsonrpc":"2.0","method":"sessions/part","params":{"request":8,"part":{"callback":1,"args":["…"]}}}
```

To stop the call, send `$/cancelRequest` with its `id`.

A `smelt.diff.Diff` in a result is `{"$diff": "…"}`. Pass it back as it is.

### When the user moves on

`/clear` or `/resume` in one UI takes the others along. `moved` names the new session, and the
subscription ends. Subscribe to the new one, which may take a moment to start.

### What waits for the user

Each entry of `requests` has a `request` ID and a `kind`:

- **`tool`:** `call` has the `tool`, its `args`, `summary`, `access` and `path`. `call_id` is that
  of the entry in the transcript. Answer `{choice, message?}`. `choice` is `yes`, `no`, `session`
  to allow the tool from now on, or `session_path` to allow its directory.
- **`question`:** `name` and `data`. Answer with whatever the name calls for, or `null` to dismiss
  it. A UI that doesn't know the name can show `data` as it is.
- **`change`:** An approver [signs](#sign-a-decision) it.

The first answer counts. The request then leaves the list for everyone.

### Act as the user

`sessions/act` takes `session` or a `subscription`, an `action` and an optional `key`. The same key again
does nothing, so you can repeat a request that lost its connection. With a `subscription`, smelt
repeats an action with a `key` for you. An action
has the authority of the person in front of a terminal, and no approver is asked.

| `do`        | Fields                                       | Effect                                                                                                                    |
| ----------- | -------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------- |
| `submit`    | `prompt: {text, images?, pasted?}`, `steer?` | Send a message, or run a slash command or `!shell`. `steer` joins the running turn.                                       |
| `continue`  | None                                         | Resume a stopped turn, or bring the next queued message forward                                                           |
| `cancel`    | None                                         | Cancel what runs                                                                                                          |
| `unqueue`   | None                                         | Take the queued messages back                                                                                             |
| `rewind`    | `history_index`                              | Go back to before that message                                                                                            |
| `answer`    | `request`, `answer`                          | Answer a request                                                                                                          |
| `restart`   | `now?`                                       | Continue in the installed smelt. A running turn goes on there, unless `now`.                                              |
| `reload`    | `now?`                                       | Reload the config after the turn, or with `now` before its next model request                                             |
| `present`   | `viewer`                                     | Your `viewer` changed, such as its focus                                                                                  |
| `leave`     | `viewer` ID, `then`                          | Your UI closes. `then` is `end`, `finish` what runs first, or `keep` running. `value` tells whether the session ends now. |
| `operation` | `operation: {method, ...}`                   | Any other method, without the limits of control                                                                           |
| `call`      | `function`, `args`                           | Call a [Lua function](api/index.md) of the session, such as `process.list`                                                |

The result is `{prompt?, value?}`: text that goes back to the prompt, such as that of a
cancelled message, and what a `call` returned.

## Errors

| `error.data.kind`     | Meaning                                                                                                    |
| --------------------- | ---------------------------------------------------------------------------------------------------------- |
| `unknown_session`     | No controllable process has this session open                                                              |
| `not_running`         | The session is saved, but no process runs it. `ended` tells [how it ended](#how-a-session-ended), if known |
| `unsupported`         | The session runs a smelt version that can't take the request                                               |
| `outdated`            | The session runs a smelt from before other terminals could show it                                         |
| `stale_turn`          | The turn to steer or cancel no longer runs                                                                 |
| `turn_running`        | The turn hasn't finished                                                                                   |
| `turn_expired`        | The turn is older than the latest 128                                                                      |
| `unknown_turn`        | The session never ran this turn                                                                            |
| `unknown_submission`  | The submission doesn't exist or its turn expired                                                           |
| `disconnected`        | The session's process ended before it answered                                                             |
| `submission_conflict` | The retry key was used with different text                                                                 |
| `response_too_large`  | The encoded response exceeds the 16 MiB frame limit                                                        |

A failed or cancelled turn answers `wait` with an error whose `data` has
`turn`, a `kind` such as `cancelled` or `rate_limited` and, when known,
`retry_at_ms` (Unix milliseconds). For a cancelled one, `cancelled_by` tells who did it, in the
form of [`by`](#how-a-session-ended). It is absent for a turn that made way for another message or a restart.

A session allows 12 concurrent waits, refreshes and event streams, and a
connection 60, leaving room for approvals and cancellation. A side question
counts until it finishes, even after disconnect.

### How a session ended

A saved session keeps `{at_ms, how, by?}` from when its process ended until one runs it
again. It is missing if an older smelt ran it last. A restart does not end a session.

- `how`: `stopped` by someone, `left` by its user with nothing to do, `idle` for too long, `disconnected` from its terminal, `done` with its one task, `failed`, or `signal`. `crashed` if its process was gone without a word, with `at_ms` from its last save. `restarting` if no other process went on with it.
- `by`: who `stopped` it, and absent for any other `how`. `"user"` in a UI that showed it, `{"session": {id, title?}}` for the `caller` that did, `"program"` for one that gave no `caller`, or `"itself"`. A `caller` is a label, not proof.
