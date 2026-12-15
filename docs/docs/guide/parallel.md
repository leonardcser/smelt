---
title: "Parallel work"
description: "Run several smelt tasks side by side in managed git worktrees, keep long shell commands in the background, and watch Claude Code subagents work."
---

# Parallel work

Give each task its own checkout, keep long commands running in the background,
and watch other agents while you keep working.

## Work in worktrees

A managed worktree gives a task its own checkout and leaves your original one
alone. Start in one:

```bash
smelt --worktree docs-audit
```

Or create, pick and enter one from a running session:

```
/worktree                        # picker and status
/worktree docs-audit --base main # create or enter
/wt docs-audit -b main           # short form
```

You can also ask the agent: "create a worktree for the docs audit". It uses the
[`enter_worktree`](../reference/tools.md#enter_worktree) tool to create the
worktree and switch into it. Outside Yolo mode, it asks first.

Names are normalized and deduplicated. Worktrees live in `<repo>/.worktrees/` by
default. Change that with `smelt.settings.worktree_root`. Entering one switches
smelt's working directory and reloads project instructions, skills, trusted
`.smelt/` config and the folders the sandbox may write.

An agent in a managed worktree does not push, open a pull request, merge into
the base checkout or remove the worktree unless you ask. If you ask it to land
changes without saying how, it commits, rebases onto the base branch, validates,
and fast-forwards the base checkout without a merge commit.

To run more than one agent from a script, use [headless mode](headless.md).

## Run commands in the background

A long `bash` call can keep running as a supervised background job. Press
`Ctrl+G` while it runs in the foreground to stop following it, then use `/ps` to
see its output or stop it. The `bash` tool rejects a trailing `&`, so smelt keeps
control of the whole process tree.

## Watch subagents

With [Claude Code](../customize/providers.md#claude-code) as the provider, its
subagents show up in `/subagents`. The viewer lists them with their live,
read-only transcripts and does not pause your conversation. smelt itself has no
built-in subagents ([why](design.md#no-built-in-subagents)).

| Key     | Action                                            |
| ------- | ------------------------------------------------- |
| `Tab`   | Switch between the run list and the transcript    |
| `Enter` | Show the selected run's transcript                |
| `Alt+S` | Stop the selected run, when its owner supports it |
| `Esc`   | Leave the transcript, or close the viewer         |
