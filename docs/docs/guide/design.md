---
title: "How smelt works"
description: "What keeps smelt light in long sessions, how Lua plugins fit in, and how it draws the screen, saves sessions and runs tasks in parallel."
---

# How smelt works

smelt is a small Rust core with a Lua API on top. The core runs the model, the tools
and the screen. Much of what you see is Lua that you can change.

```blocks Your plugins can do what the bundled ones do
!Your plugins: a theme, a tool, a new mode | Bundled plugins: `/diff`, plan mode, notifications
Lua API: commands, tools, modes, windows, events
Rust core: models, sessions, sandbox, drawing
```

## It stays light in long sessions

When new output arrives, smelt works only on that part and leaves earlier turns alone.
So a long session stays quick, and you can still search and scroll all of it, even after
[compaction](sessions.md#long-conversations). The [benchmarks](/benchmarks/) show the
numbers.

```blocks New output leaves earlier turns alone
Turn 1: kept | Turn 2: kept | Turn 3: kept | !Turn 4: worked on now
```

## Plugins change it while it runs

The [bundled plugins](../extend/bundled-plugins.md) use the same API as yours. Replace
a command, add a mode or change how the conversation looks. Save the file, and your open
session has it.

## It draws its own screen

smelt has its own terminal renderer. The prompt and the conversation each keep a cursor
and share the same [Vim motions](../reference/keybindings.md#vim-mode), so you can search
an answer, copy a line and return to where you were typing. Plugins open the same
[windows and dialogs](../extend/ui.md).

## Sessions are saved as you go

smelt writes each session to a SQLite database in the background, which makes it quick to
search and resume. `smelt export` gives you a session as JSONL to use elsewhere.

## No built-in subagents

smelt runs one agent per session. One agent in one loop is simple and easy to follow. To do
more at once, start sessions in [worktrees](parallel.md#work-in-worktrees) or
[in the background](control.md#in-the-background). With Claude Code as the provider, you can
[watch its subagents](parallel.md#watch-subagents) in smelt.
