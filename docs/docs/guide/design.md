---
title: "Why smelt"
description: "How smelt handles long transcripts, live Lua plugins, Vim motions, session storage and parallel work."
---

# Why smelt

## Small and fast

smelt ships as one Rust binary. It updates the transcript incrementally, so
new output doesn't require processing the entire session again. You can still
search and scroll through earlier turns after [compaction](sessions.md#long-conversations).
See [benchmarks](benchmarks.md) for startup, memory and CPU measurements.

## Lua plugins that reload live

The [bundled plugins](../extend/bundled-plugins.md) use the same public API as
yours. Replace a command, add a mode or change the transcript layout and save
the file to apply it to your running session.

Plugins run with your privileges, outside the sandbox. Review
[project config](../customize/index.md#project-config) before running `/trust`.

## A terminal renderer of our own

The prompt and transcript keep separate cursors and scroll positions but share
[Vim motions](../reference/keybindings.md#vim-mode). You can search a reply,
yank a snippet and return to the exact spot you were editing. Plugins can use
the same [windows and dialogs](../extend/ui.md).

## Sessions in SQLite

smelt saves sessions in the background and indexes them for search and resume.
To work with a session outside smelt, use `smelt export` to get JSONL.

## No built-in subagents

smelt runs one agent per session. For parallel tasks, use
[worktrees](parallel.md#work-in-worktrees) or run multiple
[headless sessions](headless.md). When Claude Code runs the agent, you can
[watch its subagents](parallel.md#watch-subagents) in smelt.
