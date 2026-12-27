---
title: Session control
description: Inspect, ask questions and submit work to live smelt sessions, on this machine or another one, from another program.
---

# Session control

Control a live session from another terminal or program under your account,
or [from another machine](#from-another-machine) over SSH.

**Only enable control in a trusted environment.** Processes under your account,
including unsandboxed tools and plugins, can read the conversation, spend
tokens, submit prompts as you and interrupt work.

Type `/control on` in smelt. In another terminal, run `smelt session list`
under the same account. Replace `<id>` with a session ID or a unique prefix of
eight or more characters.

```bash
smelt session get <id> messages --last 10
smelt session ask <id> 'Why did you choose this approach?'
job=$(smelt session send <id> 'Check the docs too')
smelt session wait <id> "$job"
smelt session send <id> --wait 'Summarize the changes'
```

| Command    | What it does                                                                                   |
| ---------- | ---------------------------------------------------------------------------------------------- |
| `start`    | Start a session [in the background](#in-the-background) and print its ID.                      |
| `ask`      | Ask a side question like `/btw`. Only the caller gets the answer. No tools or history changes. |
| `send`     | Queue a new turn and print its submission ID. Add `--wait` to wait for that turn instead.      |
| `get`      | Read the session or a named resource.                                                          |
| `wait`     | Wait for the result, even from another connection.                                             |
| `withdraw` | Remove a queued submission or cancel only its own running turn.                                |
| `steer`    | Add input to the active turn's next model request.                                             |
| `cancel`   | Stop the active turn.                                                                          |
| `run`      | Run a [registered command](#registered-commands).                                              |
| `last`     | Read the last nonempty assistant reply.                                                        |
| `watch`    | Follow inventory changes or live events.                                                       |
| `stop`     | End an idle session. Add `--now` to end a busy one too.                                        |
| `restart`  | Ask an idle session to restart and resume its saved conversation.                              |

`ask`, `send` and `steer` take literal text, or `-` for stdin. `ask` and `steer`
take up to 64 KiB.
Slash commands, shell escapes and `@file` references are not expanded. `ask`
uses the active model and costs tokens.

Add `--json` for scripts. Finite commands write one result on stdout and exit
nonzero on errors, with `{message, data}` on stderr.

`list`, `watch` and `start` take `--host NAME` for another machine. The others
take the address of a session there, `NAME/<id>`, as `<id>`.

## The queue

Everything waits in one queue per session: what you type, commands and what
programs send. Cancelling a turn returns queued input you typed to your
prompt. After a failed turn, it waits for you to continue. Submissions from
programs stay queued and run next in both cases. A provider limit holds the
whole queue of a terminal until the turn resumes.

`steer` joins the running turn. If the turn ends first, the text starts its
own turn. `steer` and `cancel` act on the current turn. Pass `--turn ID` with
`activity.turn` from `get` to act on that turn only.

## Results

A session keeps its latest 128 turns with its history, including the
submission and retry key that started each one. They survive a restart, so you
can wait for a result after either side reconnects. Text comes from the
history. If a rewind removed the answer, the result says so with
`text_omitted: true`.

If a connection fails before you receive the submission ID, the outcome is
unknown. To retry safely, choose a key and repeat the same text and key:

```bash
smelt session send <id> --key review-1 'Review the parser'
```

The key returns the first submission's ID, or its answer with `--wait`,
instead of queuing the text again.
It is remembered as long as its turn. Input that never started a turn stays
queued with a saved session, for when it is resumed.

Results outlive the process. While nobody runs a session, `wait`, `last` and
the resources `messages`, `turns` and `submissions` read what it saved, and
everything else fails. This also works for sessions that never had control on,
since your account can read their files anyway.

A turn records what ran, even when someone typed it in the terminal. To catch
up, remember the last turn you processed and read what finished since:

```bash
smelt session get <id> turns --after 16 --limit 32 --json
smelt session get <id> turns 17 --json
```

Process rows in order and repeat while `more` is true. IDs can skip. If
`expired_through` is greater than your cursor, you missed turns. Don't use the
latest assistant message to infer how an earlier turn ended.

## Inspect and observe

```bash
smelt session list --json | jq -r '.sessions[].session.id'
smelt session get <id> --json | jq '{model: .model.key, context, cost_usd}'
smelt session get <id> models --json | jq 'map(select(.pricing.input != null)) | sort_by(.pricing.input)'
git diff | smelt session send <id> --wait -
```

`list` shows every running session and whether its control is on. With
`--json`, `control` is absent while it is off. `list` warns about running
processes of another smelt version whose status it can't read. Restart them to
run the installed version. With `--json`, they are in `incompatible`. `get` asks the session for
a fresh snapshot. `get <id> <resource>` returns the same JSON as the method in
the [protocol reference](../reference/control-protocol.md#methods).

- **Messages:** `get <id> messages` shows user and assistant text. Add `--view content` to read user input as the model did, such as an expanded command, or `--view full` for reasoning, tool calls and their results. No view shows hidden notes. `--last N` accepts 1-200 (default 20). Pass the `before` value from `--json` to `--before` for older rows. Stop at `null`, not at an empty page. `skipped` marks an oversized item.
- **Prices:** USD per million tokens. Unknown rates are `null`, not zero, and recorded cost excludes them.
- **Usage:** `get <id> usage` reads the last report for the current login. Add `--refresh PROVIDER` for a network refresh.
- **Watching:** `watch` streams session lists as JSON lines. `watch <id> --events` streams that session's live events, not its history.

## Registered commands

Use `commands` to see what a session supports. Use `run` with the command
name **without** `/`. Pass arguments instead of opening a picker.

```bash
smelt session get <id> commands
smelt session run <id> model provider/model
smelt session run --json <id> reasoning high
smelt session run <id> compact
smelt session run <id> workspace add "~/other repo"
```

Put `--json` before the command name. Everything after the name goes to the
command. Quote each argument separately.

`run` doesn't interpret shell escapes, editor commands or Lua. UI commands
like `/thinking` stay in the terminal. If a command is busy, retry when idle.
Success means the handler finished. Background work such as `/compact` may
still be running.

A command can't widen what the session may do, such as adding a project or
raising the mode's access. It fails and names the
[method](../reference/control-protocol.md#change-a-session) to call instead,
which asks an approver.

### Expose a plugin command

Commands default to local terminal use. Set `control = true` for external
calls.

```lua
smelt.cmd.register("focus-model", function()
  smelt.model.set("provider/model")
end, { description = "Select the review model", control = true })
```

Plugins aren't sandboxed. Expose only trusted actions, validate arguments and
raise an error to fail a call. smelt checks each operation, not the command as
a whole. Tasks and timers a command starts keep the same restrictions.

## Access and lifetime

Control is off by default. It uses a local socket, or a named pipe on Windows, not a network port.
`smelt status` also shows sessions with control off, and you can always
[show them in another terminal](sessions.md#keep-a-session-running) under your
account.

- **Until smelt exits:** `/control` shows the current state. `/control on` and `/control off` survive config reloads and conversation switches.
- **At launch:** Run `smelt --control` or set `smelt.settings.control = true` in `init.lua`. Use one of these to keep a terminal controllable across restarts.
- **By project:** Use a trusted project's `.smelt/init.lua` or check the launch directory in your config:

```lua
if smelt.path.is_within('.', '~/work/trusted') then
  smelt.settings.control = true
end
```

`is_within` matches the directory and its descendants using normalized paths.
It doesn't follow symlinks or provide a sandbox.

`stop` and `restart` refuse active work, pending approvals, unsaved changes,
read-only or ephemeral sessions and terminal drafts. The error names the
reason, such as `2 inputs queued`. Restart requires saved history. The session
keeps its ID, so the same commands work once it is back.

`stop --now` ends a busy session: its turn, its background commands and what is
queued. It also drops the drafts and dialogs of whoever has it open. The history
stays, so the session can resume later. Sandboxed agents cannot use it.

### Who ended a session

A saved session remembers who ended it: you, another session, a command outside smelt, or
the session itself, for example after `--idle-exit`. Commands that need a running session say so:

```text
error: the session is saved but not running: the user closed it, 4 minutes ago; resume it only if the user asks
```

Resuming the session clears this. If its process crashed or was killed, it says that.
A cancelled turn tells who cancelled it too, as in `turn 5 cancelled by the user`.
A stop that you run in a shell inside smelt counts as done by the session of that shell.

### In the background

`smelt session start` runs a session in the background and prints its ID once
it accepts work. Give it a task, and `--wait` prints the answer instead:

```bash
smelt session start --mode read --unattended --wait 'Review the parser'

worker=$(smelt -C ~/work/api session start --mode read --unattended --idle-exit 600 'Review the parser')
smelt session send "$worker" --wait 'Now fix the first bug'
smelt session start --resume "$worker" --idle-exit 600
```

`smelt models` lists model keys from local config and cached catalogs without
starting a session. Pass a key to `smelt session start --model`.
For known reasoning efforts, use the same JSON fields as `session get <id> models`:

```bash
smelt models --json | jq '.[] | {key, efforts: .capabilities.reasoning_efforts}'
```

A background session runs without a terminal. Show it in one with
`smelt --resume <id>`, and leave it again with `/detach` or by closing the
terminal.

If your config can't satisfy an option, such as a model or a reasoning effort,
the start fails and says why.

- **When it needs you:** It waits until you attach and answer, or an approver [signs](#permission-decisions) (`--approver KEY`). With `--unattended`, it denies tool calls that need confirmation, and the model can't ask you questions. Use that when nobody is going to look. This stays so while a terminal shows it.
- **When it ends:** `--idle-exit` ends it after that many seconds without a terminal and without work, such as a turn. Reading, watching or waiting for a result is not work. Without the flag, it runs until you `stop` it or quit it in a terminal. With `--wait`, the flag defaults to 60. Either way it stays saved.
- **Resuming:** `--resume` continues a session in its directory and fails if that is gone. If the session still runs, `--resume` prints its ID and changes nothing.
- **Retrying:** With `--key KEY`, starting again continues the same session and gives it the task once. Use it in scripts that may stop halfway. A key counts for the session that runs the command, or for you outside smelt.
- **Output:** What it prints, such as errors, goes to `logs/` in the state directory.

`restart` moves it to a newly installed smelt.

To run one under a process supervisor instead, use `smelt --detached --control`
in the foreground. You can pass an initial prompt, `--resume <id>` or `--ephemeral`.
Stop it with `SIGINT` or `SIGTERM`.

If you launch smelt directly, match the child's PID to `pid` in
`smelt session watch` to learn its session ID. Stop waiting on child exit or
timeout.

`--headless` doesn't open a control socket, and no terminal can show it.

### From another machine

A session has an address: its ID, with the machine in front if that is another
one. Every command takes it, and `--resume` shows it in your terminal:

```bash
agent=$(smelt session start --host dev-vm -C work/api 'Fix the failing test')  # dev-vm/<id>
smelt session list --host dev-vm
smelt session last "$agent"
smelt --resume "$agent"
```

The name is anything `ssh` understands. That machine needs smelt installed, and
nothing else: SSH provides login and encryption, and no port or service has to
run. Everything smelt does there shares two connections, or the one of your SSH
config if that sets a `ControlPath`. Log in with keys, since smelt has no place to
ask for a password. Files, models, keys and permissions are those of that
machine, which sees you as its own user.

- **When the connection drops,** the session works on. A `wait` goes on once the machine is back. The outcome of a `send` can be unknown, so [use a key](#results) to repeat it.
- **When a lot is open:** An SSH server usually lets 10 programs share a connection. More than that work too, but each logs in by itself, so it opens slower. `MaxSessions 100` in the `sshd_config` of that machine raises the limit.
- **Further away:** `gateway/dev-vm/<id>` is the session that `gateway` calls `dev-vm/<id>`.
- **Not over SSH:** Run `smelt control --stdio` there any other way, such as with `docker exec -i`, and speak the [protocol](../reference/control-protocol.md). It serves everything on its standard input and output.

### Let another machine reach yours

A laptop can reach a server, but the server often can't reach the laptop. Run
this on the laptop, and agents on `dev-vm` can message the sessions of the
laptop as `laptop/<id>` until you stop it:

```bash
smelt control --share dev-vm --as laptop
```

Everything goes back over the SSH connection that the laptop opens. The laptop
needs no SSH server and no open port, and the other machine gets no key to it.
The [peers plugin](../extend/bundled-plugins.md#peers) uses it with
`hosts = { "laptop" }` on `dev-vm`.

- **What the other machine can do:** List the running sessions, with their titles and directories, and send [messages between agents](../reference/control-protocol.md#messages-between-agents). It can't read conversations, speak as you, start or stop sessions, or go on to other machines. The laptop enforces this.
- **Who can do it there:** Every process under your account, except sandboxed commands.
- **When the connection ends:** Messages fail until the laptop is back, and it connects again by itself. If it sleeps, the other machine notices within 20 seconds.
- **Names:** Listing and messaging `laptop` never use SSH again once it has connected, until the other machine restarts. Everything else that names it does.

### Which machines agents reach

Agents reach other machines only if you list those for
[delegate](../extend/bundled-plugins.md#delegate) or
[peers](../extend/bundled-plugins.md#peers).

### What agents can reach

Commands that an agent runs below `full` access can't see the control sockets,
so they can't speak as you in another session. Unsandboxed commands and plugins
can, even with control off, since they can show a session in a terminal of
their own. Each submission from another session names it as `from`. That is a label,
not a proof.

A plugin can let one command start sessions, as
[delegate](../extend/bundled-plugins.md#delegate) does. In that command,
`smelt session` works from the sandbox, but reaches only the sessions the command
started. They never get more access than yours, the plugin limits how many there
are, and they stop when the command ends.

## Permission decisions

**Control doesn't grant approval rights.** External changes need separate
approval to add or remove projects, change directory access, increase mode
access or switch from denying to asking above the mode's limit. Without an
approver, these changes fail.

1. On a trusted controller, pass a random 32-byte Ed25519 seed as hex on stdin to `smelt control --public-key`.
2. Set `smelt.settings.control_approver` to the hex **public key**. Keep the seed off the worker and out of agent environments.
3. Run `smelt session get <id> requests`. Check the tool arguments, resolved path or mode policy before signing.
4. From the controller, run `smelt session approve <id> <request>` or `smelt session deny <id> <request>`. Both read the seed from stdin and need access to the local socket.

A decision covers the session, the choice and everything the request shows,
and works once. For tool calls, the terminal can also answer. The first valid
answer wins. Other UI dialogs aren't permission requests.

Only one session change can await approval at a time. Switching conversations
or reloading Lua drops it.

## Rust clients

Use `smelt-control` to drive a live session without loading the engine, Lua or
storage. To run an agent in your own process instead, use `smelt-sdk`.

```rust
use smelt_control::{Host, Start};

let host = Host::ssh("dev-vm");
let start = Start { cwd: Some("work/api".into()), ..Start::default() };
let client = host.start(start).await?.session;
let job = client.submit_keyed("Review the parser", "review-1").await?;
let answer = job.wait().await?;
```

A `Host` is a place where sessions live. It can `list`, `watch`, `find`, `start`,
and read or search what is saved. `session(address)` returns a `Client` without
asking anybody. `program(..)` gives the command that runs a program on that machine from
this one, in your terminal. Every host has the same methods:

| Host                           | Sessions of                                                                            |
| ------------------------------ | -------------------------------------------------------------------------------------- |
| `Host::here()`                 | This machine, as far as they run                                                       |
| `Host::from(Here { .. })`      | This machine, with your own reader of saved ones and your own launcher                 |
| `Host::ssh("dev-vm")`          | Another machine, also one that [shares its sessions](#let-another-machine-reach-yours) |
| `Host::through(name, command)` | Wherever `command` runs `smelt control --stdio`, also on this machine                  |
| `host.host("dev-vm")`          | The machine that `host` calls `dev-vm`                                                 |

An app that needs everything on this machine too, without linking the storage,
uses `Host::through` with `smelt control --stdio`.

Clone the receipt to share a wait, or call `job.cancel()` to withdraw just that
submission. After a restart of either side, `client.receipt(id)` follows the
same submission again.

To build a UI, follow the session. `Mirror` then holds what the session holds:

```rust
use smelt_control::{feed::Mirror, Action, Followed, Host};

let client = Host::ssh("dev-vm").session(&id);
let mut follow = client.follow(None).await?;
let user = follow.handle(); // Clone it into whatever handles the input.
let mut mirror = Mirror::default();
while let Some(next) = follow.next().await? {
    let Followed::Update(update) = next else { continue };
    if mirror.apply(*update).is_err() {
        follow.handle().start_over();
    }
    draw(mirror.entries(), mirror.part("status"));
}
```

`user.act(Action::Submit { .. })` does what a person does in a UI. Actions reach the
session in order, while something awaits `follow.next()`. To act without following, use
`client.act(..)`. `user.call_function("process.list", args)` calls a
[Lua function](../reference/api/index.md) of the session. Its `next()` gives what the
callbacks in `args` get and then the answer, and dropping it stops the call. The
[protocol reference](../reference/control-protocol.md#show-a-session) describes
the updates and actions.
