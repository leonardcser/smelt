---
title: "Find, open and edit files"
description: "Find files by name or content, view and edit them inside smelt, pin one next to the conversation, or open them in your own editor."
---

# Files

Look at a file or change it yourself, without leaving smelt.

## Find a file

| Command                             | Description                                        |
| ----------------------------------- | -------------------------------------------------- |
| `/files [--git] [query]`            | Find files by name                                 |
| `/search [--git] [--regex] [query]` | Search file contents, with a preview of each match |

- Words match in any order: `lua resume` finds `runtime/lua/smelt/dialogs/resume.lua`.
- With [several projects](parallel.md#work-across-projects), `Alt+J` and `Alt+K` switch between
  all of them and each one.
- `--git` (`-g`) lists only files Git tracks.
- `--regex` (`-e`) reads a `/search` query as a regular expression.

`Enter` opens the file at the match, and `q` goes back to the results.
[File search](../customize/settings.md#file-search) sets what they list. In your shell,
`smelt files` and `smelt search` do the same without an agent.

## Open a file

- `/open src/main.rs:42:5` views a file, at a line and column if you want. Without a path, it
  lists recent files, which open where you left them.
- `/edit src/main.rs` edits it, or creates it.
- `Ctrl+click` a path in the conversation, or press `gf` on it in Vim.
- Press `o` on a file in [`/diff`](review.md).

Both commands find files as you type: `/edit mnrs` and `Enter` edits `src/main.rs`, and `Tab`
only fills it in. A full path always comes first. Start with `./`, `../`, `~/` or `/` to browse
a directory. To create a file with a name like an existing one, press `Esc` to hide the
suggestions, then `Enter`.

Images, PDFs and other binary files open in your system's default application.

## View and edit

<figure class="term term--keys" style="--cols: 84; --rows: 26" data-replay="../../assets/replays/home/edit.json" aria-label="Opening a file with /edit, adding a line, pinning it next to the conversation and dragging the divider" markdown="0"><pre class="term__screen" aria-hidden="true"></pre></figure>

| To...                                         | In the viewer | In the editor              |
| --------------------------------------------- | ------------- | -------------------------- |
| Edit the file                                 | `i`           |                            |
| Save                                          |               | `Ctrl+S` (Vim: `:w`)       |
| Close                                         | `q`           | `Alt+Q` (Vim: `:q`)        |
| Discard your changes and close                |               | `Alt+Shift+D` (Vim: `:q!`) |
| Put the line or the selection in the prompt   | `a`           | `Alt+A`                    |
| Pin it next to the conversation, or expand it | `p`           | `Alt+P`                    |
| Open it in your own editor                    | `o`           |                            |

- Drag the divider of a pinned file to resize it.
- In Vim, `:wq` saves and closes, and `:e!` loads the file from disk again.
- When the agent changes an open file, the viewer shows it. If you have unsaved changes,
  saving fails, so you never overwrite the agent's work. Copy your changes, then reload.
- The viewer shows up to 16 MiB. The editor takes UTF-8 text up to 2 MiB.
- Other programs never see a half-saved file. Symlinks and hard links stay as they are.

`Ctrl+X Ctrl+E` edits the prompt itself full screen. `Ctrl+S` puts the text back without
sending it. In a plan review, **edit** opens the plan the same way.

## Use your own editor

```lua
smelt.settings.editor.default = "external"
```

Links, results and the prompt then open in `$VISUAL`, `$EDITOR` or `vi`. `/open` and `/edit`
still open in smelt.
