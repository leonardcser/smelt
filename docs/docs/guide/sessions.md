---
title: "Sessions and long tasks"
description: "Steer the smelt coding agent mid-task, ask side questions, resume and rewind sessions, keep long conversations going with compaction and goals, and get notified when a turn ends."
---

# Sessions and long tasks

Talk to the agent while it works, come back to a session days later, and keep a
long task going without starting over.

## Steer while it works

You don't have to wait for a response to finish. Keep typing:

- `Enter` while busy queues your message for after the turn.
- `Ctrl+Enter` or `Ctrl+Q` steers the response in progress.
- `Enter` on an empty prompt promotes the next queued message to steering. The
  agent reads it once its running tools return.
- A second empty `Enter` sends the message now. If the agent waits for commands or
  subagents, they keep running in the background. Otherwise it interrupts and
  starts that message as a fresh turn.
- `Esc` pulls queued messages back into the prompt so you can edit them.
- `Esc Esc` cancels active work.
- `Enter` on an empty prompt after an interrupt continues the turn where it
  stopped. When idle, it continues from the last response.

<figure class="term term--keys" style="--cols: 110; --rows: 30" data-replay="../../assets/replays/queue.json" aria-label="Queueing two messages while the agent works, then promoting the queue" markdown="0"><pre class="term__screen" aria-hidden="true"></pre></figure>

In vim visual mode, these keys act on the selection, so `Enter` sends only the
selected text. Messages queued during compaction run after it finishes.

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

Every conversation is saved after each turn, so you can leave and come back days
later without explaining the codebase again.

```bash
smelt --resume              # open the session picker
smelt --resume <SESSION_ID> # resume a specific session
```

Inside smelt, `/resume` does the same. The picker lists this project's sessions,
including those from its worktrees, each tagged with the worktree it ran in.
`Ctrl-W` switches to every project. Type to search, with the best match next
to the input. Titles and locations come first. Try `resume picker`, `rp`, or
`resumepicker` for a worktree named `resume-picker`. A full session slug works
too.

From three characters on, the picker also searches saved conversations for the
literal phrase. Matches in your messages rank above matches only in replies or
summaries. The preview opens at the latest match, or at the end if only the
name matched. Clear the filter to return to the chronological fork tree.

Other session tools:

- `/fork` copies the conversation into a new session, so you can try another
  approach without losing the first.
- `/session` shows the id, paths, worktree, model, context usage, costs and
  compactions. Press `c` to copy the id or `y` to copy everything.
- `smelt --ephemeral` starts a throwaway session that is deleted on exit and
  never shows up in resume lists.

For health checks, backups and cleanup, see
[Session maintenance](../reference/cli.md#session-maintenance).

## Rewind to an earlier turn

When a conversation takes a wrong turn, press `Esc Esc` while idle, or run
`/rewind`. Pick one of your messages and the conversation rolls back to just
before it, with that message back in the prompt to edit and send again. Text you
had in the prompt stays, below the message.

<figure class="term term--keys" style="--cols: 110; --rows: 30" data-replay="../../assets/replays/rewind.json" aria-label="Pressing Esc Esc, picking an earlier turn and getting its message back in the prompt" markdown="0"><pre class="term__screen" aria-hidden="true"></pre></figure>

Rewind stops the background tasks the removed turns wait for and keeps servers
running. With Claude Code, it stops all of them.

## Long conversations

smelt compacts automatically. When a request would use more than 80% of the
model's context window, it summarizes older messages and keeps recent turns. The
transcript stays intact, and the prompt bar shows how full the window is. A `?`
means the number is from another model and refreshes after the next response.
`/context` shows how the window is used: system prompt, tools, skills and
history.

Use `/compact` to compact now and choose what the summary keeps:

```
/compact keep details about the auth refactor
```

If compaction cannot fit the model's context, smelt offers to keep the session,
retry, or archive the history and continue in a fresh session. The model stays
the same, and the old session remains available.

Press `Esc Esc` to cancel foreground compaction. Tune the automatic behavior with the
`auto_compact`, `compact_threshold` and `compact_keep_recent_groups`
[settings](../customize/settings.md).

To reduce waiting, let smelt learn when to start summarizing in the background.
This is off by default and may use more tokens.

```lua
smelt.settings.compact_ahead = true
```

At the threshold, smelt uses a ready summary and keeps every message added
since it started. If the summary is still running, the agent can keep working
until halfway between the threshold and the full window (90% by default).
Without a head start, smelt waits at the threshold as usual.

Background summaries survive turn cancellation and serve the next turn.
A rewind, session change or reload discards them.

## Goals and auto-continue

To keep smelt working on a task across turns, enable goals in
[`init.lua`](../customize/index.md#your-config):

```lua
require("smelt.plugins.goal")
```

Start a goal with `/goal`:

```
/goal implement the approved migration and validate every package
```

| Command                             | Effect                                                      |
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

New goals queue behind the current turn. Pausing or clearing a goal takes
effect immediately without interrupting that turn. Queued messages always
run before auto-continue. See [`auto_continue`](../customize/settings.md)
for the session-wide policy.

## Quota and rate limits

smelt keeps queued messages and retries the interrupted turn when quota
returns, even without an active goal. Press `Enter` on an empty prompt to
retry now or `Esc Esc` to stop retrying.

Automatic retries stop when `auto_continue` is `"off"`, a goal is paused or
blocked, or the goal that started the turn is complete or cleared.

## Get notified when a turn ends

`/notify` sends a desktop notification when the next turn finishes. Use
`/notify on` or `off` for the session, `/notify clear` to return to your
default, and `/notify status` to check. To make it the default:

```lua
smelt.settings.notifications = {
  turn_end = true,
}
```

Delivery depends on your terminal and operating system.

## Search and copy the conversation

Focus the transcript with `Ctrl+W` then `k`, and press `/` to search forward or
`?` to search backward. `n` and `N` move between matches, `Ctrl+C` returns to
the prompt, and `/nohl` clears the highlights.
[Transcript keys](../reference/keybindings.md#transcript) lists the rest.

`/copy` (or `/yank`) copies the latest message to the clipboard. Pass a count, a
role filter or headers for more:

```
/copy --role assistant 2
/copy --headers 1
```
