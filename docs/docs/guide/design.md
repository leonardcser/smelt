---
title: "Why smelt"
description: "How smelt differs from other coding agents: small and fast, Lua plugins that reload live, its own renderer with vim everywhere, sessions in SQLite and no built-in subagents, and what each choice costs."
---

# Why smelt

smelt is a coding agent for the terminal, like Claude Code, Codex or opencode.
It makes five choices that set it apart. Each one has a cost, listed below.

| Choice                    | What you get                                          | What it costs                         |
| ------------------------- | ----------------------------------------------------- | ------------------------------------- |
| Small and fast            | Low memory, idle CPU near zero, instant typing        | Every change must say what it affects |
| Lua plugins, live reload  | Change smelt by saving a file                         | Plugins are not sandboxed             |
| Its own renderer          | Windows, layers and vim motions everywhere            | We maintain a renderer ourselves      |
| Sessions in SQLite        | Fast search, resume and rewind                        | Sessions are not plain files          |
| No built-in subagents     | One agent loop that is simple and predictable         | You build orchestration yourself      |

## Small and fast

**Choice.** smelt is one Rust binary. The transcript is incremental: new output
costs work in proportion to its size, and old output costs nothing. So smelt
never hides part of a long session. You can always scroll, search and fold the
whole thing, even after the model's context has been compacted.

**What you get.** In the [benchmarks](benchmarks.md), smelt installs in 45 MiB,
starts in 34 ms and uses 20 MiB at start. It uses the least memory of the seven
agents after 64 turns (104 MiB) and the least CPU when idle. The test suite
holds it to these limits:

- While a response streams, typing appears within 16.7 ms (one frame at 60 fps)
  for 95% of keypresses.
- Keystrokes, scrolling and folding take under 1 ms with 32,000 blocks in the
  session, and do not slow down as it grows.
- Scrolling deep into a long file costs the same as scrolling near the top.

Seventeen fuzz targets cover the event loop, the Lua bindings, the editor,
provider streams, the engine turn loop and the session store. They find odd
failures, such as a resize during a stream, before you do.

**Cost.** Every change must say what it affects. This is more work than
redrawing everything. And smelt is not the leanest at everything: `fx` installs
smaller and starts faster, and several agents use less CPU on a busy task.

## Lua plugins that reload live

**Choice.** Keymaps, commands, tools, modes and the UI itself (the statusline,
the spinner, how the transcript looks) are Lua files. There is no build step.
Save a file and the change applies in your running session.

**What you get.** Changing how your agent looks or behaves takes one saved file,
not a fork and a compile. Lua is small, simple and easy to embed, which is why
Neovim chose it too. The bundled plugins use the same public API as yours, so
every example in the docs is code that ships. See the [gallery](../gallery/index.md)
for small plugins in action.

**Cost.** Plugins run with your user's privileges and are not sandboxed.
Project-local `.smelt/` config needs `/trust` before it loads, and any edit asks
again.

## A terminal renderer of our own

**Choice.** smelt does not use [ratatui](https://ratatui.rs). It has its own cell
grid, layout engine and window system, written in Rust. The grid and layout
engine are the standalone
[`smelt-term`](https://github.com/leonardcser/smelt/tree/main/crates/term) crate
([crates.io](https://crates.io/crates/smelt-term)). Windows and the editor build
on it in `smelt-edit`. smelt still uses `crossterm` to read input and write to
the terminal.

**What you get.**

- *Redraw only what changed.* ratatui asks the app to describe the whole UI
  again on every frame. In smelt, every surface keeps its state and redraws only
  when something changed, so a long transcript costs nothing while you are not
  touching it.
- *Real windows, vim everywhere.* The transcript, the prompt and every dialog
  are windows that own their cursor, scroll and focus, and dialogs float above
  them in an explicit order. So you search, select and yank text in the
  transcript with the same [vim motions](../reference/keybindings.md#vim-mode)
  as in the prompt. Plugins use the same windows as the built-in UI.

**Cost.** We maintain a renderer that most projects get from a library. Terminal
quirks, such as wide characters and resize signals, are ours to fix.

## Sessions in SQLite

**Choice.** smelt saves your sessions in SQLite, not in plain files.

**What you get.** A session is a lot of structured data that must be found
quickly: search, resume, rewind, history. A database gives indexes, which make
those lookups fast, and schemas, which let the format change safely between
releases. Saving happens in the background, so typing never waits for the disk.

**Cost.** Sessions are not human-readable files. Use `smelt` to read them, or
`smelt inspect` to browse them in a web UI.

## No built-in subagents

**Choice.** smelt has no subagents: other agent instances with their own
context, tools and permissions.

**What you get.** Subagents add a lot to decide: what context they inherit,
which permissions they get, how results return, how they are cancelled and how
they show in the transcript. Orchestration has many valid shapes: fan-out,
pipelines, reviewers, planners. smelt keeps one agent loop that is simple and
predictable instead of imposing one shape on everyone.

**Cost.** You get no ready-made orchestration. Build the shape you need as a
[plugin](../extend/index.md), or run more than one smelt in
[headless mode](headless.md). With Claude Code as the provider, you can
[watch its subagents](parallel.md#watch-subagents).
