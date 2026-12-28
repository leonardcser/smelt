---
title: "Parallel work"
description: "Run several smelt tasks side by side in managed git worktrees, work across projects, keep long shell commands in the background and watch subagents."
---

# Parallel work

Run several tasks at once, each in its own checkout, or one task across several
projects.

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

```blocks One repository, one checkout per task
Your checkout: stays as you left it
`docs-audit`: smelt edits the docs | `fix-login`: smelt fixes a bug | `new-api`: smelt adds a feature
```

You can also ask the agent: "create a worktree for the docs audit". Outside Yolo
mode, it asks first.

- Worktrees go in `<repo>/.worktrees/`. Set [`worktree_root`](../customize/settings.md#worktree_root) to
  change that.
- A new one starts from `main`, then `master`, then `HEAD`, unless you name a base.
- Entering one also loads its instructions, skills and trusted `.smelt/` config,
  and moves the sandbox there.
- The agent does not push, open a pull request, merge or remove the worktree
  unless you ask. Asked to land its changes, it commits, rebases onto the base
  branch, runs the checks and fast-forwards, without a merge commit.

To run more than one agent from a script, use [headless mode](headless.md) or sessions
[in the background](control.md#in-the-background).

## Work across projects

Add another checkout to the session, and `/files`, `/search` and `@` find its
files too:

```
/workspace add ../backend # or no path, to pick one
/workspace                # switch the active project
/workspace remove         # detach one
```

- The picker finds Git checkouts below your home directory, or below your own
  [search roots](../customize/settings.md#directory-roots). Start with `~`, `/` or
  `..` to browse, and press `Tab` to step into a directory.
- In `/files`, `/search` and `/diff`, press `Alt+J` and `Alt+K` or click the project in the
  title to switch project. `/files` and `/search` start with all of them.
- In `/files` and `@`, you can also start with a project's name: `backend/main.rs`.
- The agent is told where the added project's `AGENTS.md` and `AGENTS.local.md` are, and to read
  them before working there.
- An added project's own Lua config is not trusted.

If the agent only needs to write to a directory, use `/access add <path>`.
`/access read` makes one read-only, `/access remove` takes a grant back, and
`/access` lists them all. Grants last until you quit. Projects stay with the
session, so resuming or forking it attaches them again.

To let the agent add and remove projects itself, enable the `workspace` tool:

```lua
require("smelt.plugins.workspace")
```

## Run commands in the background

Press `Ctrl+G` to move the running commands to the background, so the agent goes on without
them. The bar above the prompt reminds you after 10 seconds, or at once when you steer. A
command that takes longer than its timeout moves there on its own.

`/ps` lists them by what the agent says they do, or by their command, with the latest output of
the selected one. `Enter` opens its full command, start time, folder and whole output, and `x`
stops it. Finished commands stay in the list as long as smelt keeps their output.

## Watch subagents

With [Claude Code](../customize/providers.md#claude-code) as the provider, its
subagents show up in `/subagents` with their live transcripts. smelt itself has
no built-in subagents ([why](design.md#no-built-in-subagents)).

`/subagents` also lists sessions this one started directly, here or on another
machine. It checks only machines where it started a session. Headless runs show
their live status, but you cannot open or stop them here. An ephemeral run
leaves the list when it exits.

| Key      | Action                                         |
| -------- | ---------------------------------------------- |
| `Tab`    | Switch between the run list and the transcript |
| `Enter`  | Show the selected run's transcript             |
| `Ctrl+X` | Stop the selected run, if supported            |
| `o`      | Open the agent's session, if it has its own    |
| `Esc`    | Leave the transcript, or close the viewer      |
