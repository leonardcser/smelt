---
title: "Parallel work"
description: "Run several smelt tasks side by side in managed git worktrees, keep long shell commands in the background, and watch Claude Code subagents work."
---

# Parallel work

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

smelt normalizes names and resolves duplicates. Worktrees go in
`<repo>/.worktrees/`, even when created from another worktree. Set
`smelt.settings.worktree_root` to change the location.

Entering a worktree changes the working directory and reloads project
instructions, skills, trusted `.smelt/` config and sandbox write permissions.

An agent in a managed worktree does not push, open a pull request, merge into
the base checkout or remove the worktree unless you ask. If you ask it to land
changes without saying how, it commits, rebases onto the base branch, validates,
and fast-forwards the base checkout without a merge commit.

To run more than one agent from a script, use [headless mode](headless.md).

## Run commands in the background

Press `Ctrl+G` to move every running command to the background, so the agent goes
on without them. After 10 seconds, or at once while a steer waits, the bar above
the prompt reminds you and counts them. The `bash` tool rejects a trailing `&`. Use `/ps` to read output, stop a
command or check its exit status. Finished commands stay listed while smelt retains their output.

## Watch subagents

With [Claude Code](../customize/providers.md#claude-code) as the provider, its
subagents show up in `/subagents`. The viewer lists them with their live,
read-only transcripts and does not pause your conversation. smelt itself has no
built-in subagents ([why](design.md#no-built-in-subagents)).

| Key      | Action                                         |
| -------- | ---------------------------------------------- |
| `Tab`    | Switch between the run list and the transcript |
| `Enter`  | Show the selected run's transcript             |
| `Ctrl+X` | Stop the selected run, if supported            |
| `Esc`    | Leave the transcript, or close the viewer      |
