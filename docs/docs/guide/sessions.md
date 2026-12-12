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
- `Enter` on an empty prompt promotes the next queued message to steering. A
  second empty `Enter` interrupts and starts that message as a fresh turn.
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
conversation, so the model already knows the context. `Esc` or `q` closes it.
The side question is text only: it cannot call tools, and neither it nor its
answer joins the conversation.

## Resume a session

Every conversation is saved after each turn, so you can leave and come back days
later without explaining the codebase again.

```bash
smelt --resume              # open the session picker
smelt --resume <SESSION_ID> # resume a specific session
```

Inside smelt, `/resume` does the same. Other session tools:

- `/fork` copies the conversation into a new session, so you can try another
  approach without losing the first.
- `/session` shows the id, paths, worktree, model, context usage, costs and
  compactions. Press `c` to copy the id or `y` to copy everything.
- `smelt --ephemeral` starts a throwaway session that is deleted on exit and
  never shows up in resume lists.
- `smelt inspect` opens saved sessions and provider requests in a local web UI.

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

Press `Esc Esc` to cancel compaction. Tune the automatic behavior with the
`auto_compact`, `compact_threshold` and `compact_keep_recent_groups`
[settings](../customize/settings.md).

To reduce waiting, let smelt learn when to start summarizing in the background.
This is off by default and may use more tokens.

```lua
smelt.settings.speculative_compaction = true
```

A positive `compact_ahead_tokens` overrides automatic timing.

## Goals and auto-continue

A goal is an objective that smelt keeps working on across turns, with a progress
label in the goal bar. Goals are opt-in. Enable the bundled plugin in
`~/.config/smelt/init.lua`:

```lua
require("smelt.plugins.goal")
```

This adds `/goal`, the goal tools, the goal bar, and goal-aware continuation.
Create a goal only when you want smelt to keep going on a defined task:

```
/goal implement the approved migration and validate every package
```

| Command | Effect |
| ------- | ------ |
| `/goal` or `/goal status` | Show the objective, state, progress and auto-continue state |
| `/goal progress <label>` | Set the progress label in the goal bar |
| `/goal summary <label>` | Set a shorter goal-bar summary |
| `/goal pause` | Pause the goal and its auto-continue |
| `/goal resume` | Reactivate the goal and continue once idle |
| `/goal block [reason]` | Mark the goal blocked |
| `/goal done` | Mark the goal complete |
| `/goal clear` (or `cancel`, `stop`) | Remove the goal without completing it |
| `/goal auto on\|off` | Turn idle auto-continue on or off |

Goal commands take effect at once, even while the agent works, and don't
interrupt the current turn. `/goal auto off` lets the current turn finish and
stops further continuation. A goal created while the agent is busy is queued
like any message. You can also ask the agent to clear a goal.

**Auto-continue** runs only while idle, and your queued messages always go
first. Set it with `smelt.settings.auto_continue`: `"goal"` (default) continues
active goals, `"off"` never continues, and `"always"` continues any idle
session. `"always"` does not need the goal plugin.

### Quota and rate limits

If a provider reports a quota or rate-limit error, smelt pauses, queues anything
you type, and resumes the interrupted turn on its own. When the provider gives a
reset time, smelt shows `quota exceeded · resuming at 14:30` and resumes then.
For Claude Code, Codex and Kimi Code, smelt also checks your usage every 5
minutes and resumes early when a limit has room. If a retry fails with no new
reset time, it retries with a growing delay.

This finishes work you already asked for, so it also happens in `"goal"` mode
without a goal. It does not happen with `"off"`, while a goal is paused or
blocked, or for a goal's own turn once that goal is done or cleared. Press
`Enter` on an empty prompt to retry now, or `Esc Esc` to stop retrying. Queued
messages are kept.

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
