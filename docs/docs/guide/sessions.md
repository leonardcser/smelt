---
title: "Sessions and long tasks"
description: "Steer the smelt coding agent mid-task, ask side questions, resume and rewind sessions, keep long conversations going with compaction and goals, and get notified when a turn ends."
---

# Sessions and long tasks

Steer the agent while it works, come back to a session later, and keep long tasks going.

## Steer while it works

You don't have to wait for a response to finish. Keep typing:

- `Enter` while busy queues your message for after the turn. `↑` marks a message that is
  still on its way to the session.
- `Ctrl+Enter` or `Ctrl+Q` steers the response in progress.
- `Enter` on an empty prompt promotes the next queued message to steering. The
  agent reads it once its running tools return.
- A second empty `Enter` sends the message now. If the agent waits for commands or
  subagents, they keep running in the background. Otherwise it interrupts and
  starts that message as a fresh turn. While the context is being compacted,
  the message waits for that to finish.
- `Esc` pulls queued messages back into the prompt so you can edit them. While
  scrolled up, press `Esc Esc` first to jump to the latest output.
- `Esc Esc` cancels active work.
- `Enter` on an empty prompt after an interrupt continues the turn where it
  stopped. When idle, it continues from the last response.

<figure class="term term--keys" style="--cols: 110; --rows: 30" data-replay="../../assets/replays/queue.json" aria-label="Queueing two messages while the agent works, then promoting the queue" markdown="0"><pre class="term__screen" aria-hidden="true"></pre></figure>

## Ask a side question

`/btw <question>` asks something without touching the turn in progress. The
answer streams into a dialog above the prompt. It is built from the live
conversation, so the model already knows the context.

- `Tab` moves to the input below the answer, where `Enter` sends a follow-up.
  Follow-ups see the earlier answers and what the agent has done since.
- `f` saves the conversation and the side chat as a new session. You stay in
  this one and the agent keeps working. Open the copy with `/resume`, where the
  agent can use tools again.
- `Esc` or `q` closes the dialog and discards the side chat.

Side questions are text only: they cannot call tools, and neither they nor their
answers join the conversation.

## Resume a session

Every conversation is saved after each turn.

```bash
smelt --resume              # open the session picker
smelt --resume <SESSION_ID> # resume a specific session
```

Inside smelt, `/resume` does the same. It lists the sessions of this project and its
worktrees, and `Ctrl+W` shows those of every project. Type to search titles and
worktrees. From three characters on, it also searches what was said.

### Keep a session running

`/detach` gives your terminal back while the agent goes on working in the background. Come back
from any terminal:

```bash
smelt --resume <SESSION_ID>
```

- Several terminals can show a session at once. Each has its own prompt and scroll position. The
  queue is shared, and the first answer to a question counts.
- If you close the terminal without `/detach` while the agent works, it finishes first. The session
  ends once it has nothing left to do or needs an answer, and stays saved.
- After `/detach`, the session runs until you `/exit` it, even when you close the next terminal. When
  it needs an answer, it waits until you come back.
- `/exit` ends the session. While the agent or a command works, it asks you to press
  `Ctrl+C` to confirm.
- If you resume another session from a detached one, both keep running.

`smelt session list` shows the running sessions. To start one in the background, use
[`smelt session start`](control.md#in-the-background).

### Use a session on another machine

`--host` shows a session that runs on another machine, which has smelt installed:

```bash
smelt --host dev-vm -C work/api           # start one in ~/work/api there
smelt --resume dev-vm/<SESSION_ID>        # show one that runs or is saved there
```

The name is anything `ssh` understands, such as a host from your `~/.ssh/config`. Scripts, other
programs and Lua [use the same addresses](control.md#from-another-machine).

- **There:** the agent with its tools, files, models, keys, permissions, `AGENTS.md` and the
  `init.lua` of that machine.
- **Here:** the theme, layout, keys and other looks from your own `init.lua`. Links, the clipboard
  and notifications work on this machine, and pasted images are sent along.
- **Also there:** programs that you open. `/shell` is a shell on that machine, and `/edit`,
  `/files`, `/search` and the commit editor of `/diff` run in its smelt.
- **When the connection drops,** the agent works on. The UI connects again by itself and catches up.
- **When you leave,** the session ends after a while without work. After `/detach`, it goes on until
  you `/exit` it.

### Show a session inside another program

A program that lists sessions can show one with `--preview`, such as a terminal
multiplexer beside its list:

```bash
smelt --preview --resume <SESSION_ID>
```

- It takes the address of a session that runs, such as `dev-vm/<id>` on another machine. It doesn't
  start that one, only those that you open in it.
- While its terminal has no focus, the session does not count it as open. It keeps no
  session running, and a turn that ends still needs your attention.
- Once it has the focus, you can type, scroll and answer as in any other terminal.
- Closing it leaves the session as it was.
- When you go on in another session, as with `/clear` or `/resume`, it writes
  `OSC 7635 ; session ; <address> BEL`, so the program around it knows which one it shows.

### More for sessions

- `/fork` copies the conversation into a new session, so you can try another
  approach without losing the first.
- `/session` shows its id, paths, model, context and costs. Press `c` to copy the id.
- `smelt --ephemeral` starts a session that is not saved. It is gone once it ends.
- [`smelt session`](../reference/cli.md#smelt-session) checks and backs up all sessions.

## Rewind to an earlier turn

Press `Esc Esc` while idle, or run `/rewind`, and pick one of your messages. The
conversation goes back to just before it, with the message in the prompt to edit and send
again. Your files stay as they are.

<figure class="term term--keys" style="--cols: 110; --rows: 30" data-replay="../../assets/replays/rewind.json" aria-label="Pressing Esc Esc, picking an earlier turn and getting its message back in the prompt" markdown="0"><pre class="term__screen" aria-hidden="true"></pre></figure>

Background commands the removed turns wait for are stopped, and servers keep running. With
Claude Code, all of them stop.

## Long conversations

When the model's context window is 80% full, smelt summarizes the older messages for it.
You still see the whole conversation. The prompt bar shows how full the window is.

Compact now, and say what the summary should keep:

```
/compact keep details about the auth refactor
```

`Esc Esc` cancels it. Change when it happens with
[`auto_compact`](../customize/settings.md#auto_compact), [`compact_threshold`](../customize/settings.md#compact_threshold) and
[`compact_keep_recent_groups`](../customize/settings.md#compact_keep_recent_groups).

To wait less, let smelt start the summary early, in the background. This may use more
tokens:

```lua
smelt.settings.compact_ahead = true
```

### What fills the context

`/context` draws the context window as a grid in which every square is an equal
share. It costs no request and adds nothing to the conversation.

| Legend       | What it contains                                                                             |
| ------------ | -------------------------------------------------------------------------------------------- |
| System       | smelt's own rules, or your `--system-prompt`                                                 |
| Skills       | Names and short descriptions of the available skills                                         |
| Instructions | The global `AGENTS.md` and the nearest project `AGENTS.md` and `AGENTS.local.md`             |
| Plugins      | Instructions added by plugins                                                                |
| Tools        | Names, descriptions and schemas of the tools                                                 |
| History      | Messages, tool results, loaded skills and compaction summaries                               |
| Free         | Space left                                                                                   |

Numbers marked `~` are estimates: bytes divided by four. Your provider may count
differently. Agents with their own context, such as Claude Code, show `partial`.

### Keep the details in view

`F12` opens the inspector, a small window that updates while you work. Drag its title to move
it, and press `Tab` for the next tab:

| Tab         | Shows                                                     |
| ----------- | --------------------------------------------------------- |
| **session** | Model, context, tokens, cost, compactions and directory   |
| **timing**  | How long smelt takes to draw, and what takes the longest  |

`F12` again or `Esc` closes it.

## Goals and auto-continue

A goal keeps the agent working over several turns until the task is done. It is opt-in, in
[`init.lua`](../customize/index.md#your-config):

```lua
require("smelt.plugins.goal")
```

Then give it one:

```
/goal implement the approved migration and validate every package
```

| Command                             | Description                                                 |
| ----------------------------------- | ----------------------------------------------------------- |
| `/goal` or `/goal status`           | Show the objective, state, progress and auto-continue state |
| `/goal progress <label>`            | Set the progress label in the goal bar                      |
| `/goal summary <label>`             | Set a shorter goal-bar summary                              |
| `/goal pause`                       | Pause the goal and its auto-continue                        |
| `/goal resume`                      | Reactivate the goal and continue once idle                  |
| `/goal block [reason]`              | Mark the goal blocked                                       |
| `/goal done`                        | Mark the goal complete                                      |
| `/goal clear` (or `cancel`, `stop`) | Remove the goal without completing it                       |
| `/goal auto on\|off`                | Turn idle auto-continue on or off                           |

Your queued messages always go first. To continue without a goal, or never, change the
[`auto_continue`](../customize/settings.md#auto_continue) setting.

## Quota and rate limits

When you run into a limit, smelt continues the turn once the quota is back. Press `Enter`
on an empty prompt to retry now, or `Esc Esc` to stop. With `auto_continue = "off"`, it
does not retry.

## Get notified when a turn ends

`/notify` sends a desktop notification when the next turn ends, and `/notify on` after
every turn of the session. To always get them:

```lua
smelt.settings.notifications = {
  turn_end = true,
}
```
