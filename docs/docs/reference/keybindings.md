---
title: "Keybindings reference"
description: "Every smelt key binding: input, modes, vim mode, transcript, command line, completer, dialogs and Esc chords, plus how to rebind them."
---

# Keybindings

Every default key, by where it works. To change them, see
[Custom keybindings](#custom-keybindings). If a modified `Enter` or a `Cmd` key
does nothing, see [Terminal setup](#terminal-setup).

## Input

### General

| Key                             | Action                                                    |
| ------------------------------- | --------------------------------------------------------- |
| `Enter`                         | Send message; while the agent is running, queue for later |
| `Ctrl+Enter` / `Ctrl+Q`         | Steer the current response                                |
| `Ctrl+J` / `Shift+Enter`        | Insert newline                                            |
| `Ctrl+R`                        | Fuzzy search input history                                |
| `Ctrl+S`                        | Stash / unstash input                                     |
| `Ctrl+C`                        | Clear input (undoable) / cancel agent / quit              |
| `Ctrl+G`                        | Move running commands and agents to the background        |
| `Ctrl+T`                        | Cycle reasoning effort                                    |
| `Shift+Tab`                     | Cycle mode (read → plan → write → yolo)                   |
| `Ctrl+End`                      | Jump the transcript to the bottom and follow it           |
| `Esc`                           | Dismiss / unqueue messages                                |
| `Esc Esc`                       | Jump to latest output / cancel agent / rewind             |
| `↑` / `↓` / `Ctrl+P` / `Ctrl+N` | Previous / next line (history at edges)                   |
| `Tab`                           | Accept the suggestion                                     |
| `Ctrl+→`                        | Accept the next part of the suggestion                    |
| `F1`                            | Open help                                                 |
| `F5`                            | Reload Lua config                                         |
| `F12`                           | Toggle the inspector: session details and frame timing    |
| `Cmd+V`                         | Paste text or image from clipboard                        |
| `Ctrl+click` (vim: `gf`)        | View the image under the pointer full screen              |

How queueing and steering work while the agent responds is in
[Steer while it works](../guide/sessions.md#steer-while-it-works).

### Prompt

- `Ctrl+C` clears the input, cancels the agent, or quits, depending on context.
  A second press right after a clear does nothing, so a double tap never quits
  or cancels by accident. Undo brings the cleared input back.
- `Ctrl+S` stashes your input and gives you a blank prompt. `Ctrl+S` again
  restores it, with its own undo history. Restoring into a prompt that is not
  empty puts the stashed text above it. In vim visual mode, it stashes only the
  selection.
- After each turn the agent may suggest your next message as dim ghost text.
  `Tab` accepts it, `Esc` dismisses it and typing hides it. Turn it off with
  `smelt.settings.show_prediction = false`.
- A long prompt scrolls inside its own box. Use the mouse wheel, `PgUp` and
  `PgDn`, or `Alt+<` and `Alt+>`.
- Drag the prompt's top bar up for more room or down for less, and double-click
  it to go back to automatic sizing. Dialogs docked above the prompt resize the
  same way, so you can read a long `write_file` confirm before you approve.

### Cursor

| Key                            | Action                 |
| ------------------------------ | ---------------------- |
| `Ctrl+A` / `Home` / `Cmd+Left` | Beginning of line      |
| `Ctrl+E` / `End` / `Cmd+Right` | End of line            |
| `Ctrl+F` / `Right`             | Forward one character  |
| `Ctrl+B` / `Left`              | Backward one character |
| `Alt+F` / `Alt+Right`          | Forward one word       |
| `Alt+B` / `Alt+Left`           | Backward one word      |
| `Alt+<` / `Cmd+Up`             | Start of buffer        |
| `Alt+>` / `Cmd+Down`           | End of buffer          |
| `PgUp` / `Alt+V`               | Page up                |
| `PgDn` / `Ctrl+V`              | Page down              |

### Editing

| Key                                           | Action                         |
| --------------------------------------------- | ------------------------------ |
| `Backspace`                                   | Delete backward                |
| `Delete` / `Ctrl+D`                           | Delete forward                 |
| `Alt+Backspace` / `Ctrl+W` / `Ctrl+Backspace` | Delete word backward           |
| `Alt+D` / `Alt+Delete`                        | Delete word forward            |
| `Cmd+Backspace`                               | Delete to start of line        |
| `Ctrl+K`                                      | Kill to end of line            |
| `Ctrl+U`                                      | Kill to start of line          |
| `Ctrl+Y`                                      | Yank (paste killed text)       |
| `Alt+Y`                                       | Yank-pop (cycle kill ring)     |
| `Alt+U`                                       | Uppercase word                 |
| `Alt+L`                                       | Lowercase word                 |
| `Alt+C`                                       | Capitalize word                |
| `Ctrl+_` / `Cmd+Z`                            | Undo                           |
| `Alt+_` / `Cmd+Shift+Z`                       | Redo                           |
| `Ctrl+X Ctrl+E`                               | Edit the prompt full screen    |

When `smelt.settings.system_clipboard` is enabled (the default), `Ctrl+Y` and
the vim `p` / `P` commands share the system clipboard with the internal kill
ring: yanking pushes to both, and pasting prefers external clipboard text if it
changed since the last yank. Disable the setting when OSC 52 clipboard writes
are unreliable; bracketed terminal paste still works.

### Selection (non-vim)

| Key                                                                           | Action                  |
| ----------------------------------------------------------------------------- | ----------------------- |
| `Shift+Left` / `Shift+Right`                                                  | Select character        |
| `Shift+Up` / `Shift+Down`                                                     | Select line             |
| `Shift+Alt+Left` / `Shift+Alt+Right` / `Shift+Ctrl+Left` / `Shift+Ctrl+Right` | Select word             |
| `Shift+Home` / `Shift+End`                                                    | Select to line boundary |
| `Cmd+C`                                                                       | Copy selection          |
| `Cmd+X`                                                                       | Cut selection           |

Drag with the mouse in the prompt or transcript to select text. Releasing the
drag copies the selection to the clipboard. While dragging the status bar shows
a temporary `VISUAL` indicator.

A code block, block quote or heading copied on its own copies its text, without
its fences, `>` or `#`. Selected together with the text around it, it copies as
Markdown. Blank rows at the edges of a selection are left out.

Double-click selects a word in normal text or a table cell in rendered Markdown
tables. Triple-click selects a line in normal text or the whole rendered table
block when the click lands inside a table.

!!! note

    `Cmd` keybindings depend on terminal support. Some terminals intercept
    `Cmd` combinations for their own features (tabs, scrollback). If a `Cmd`
    binding doesn't work, check your terminal's settings.

## Modes

smelt has four agent modes: `read`, `plan`, `write`, and `yolo`. Each allows
tool calls up to its own [access level](permissions.md#modes). The active mode is shown in the status bar. Cycle with
`Shift+Tab`. Bindings can be scoped to a specific mode through the Lua API
(`smelt.keymap.set`); see the
[Themes and keymaps](../customize/appearance.md#keymaps).

## Vim mode

Set `smelt.settings.vim = true` in config to enable vim mode. If you already live in
Vim, this keeps your muscle memory intact: navigate the transcript, edit the
prompt, and select text with the same chords you use in your editor. Supports
insert, normal, and visual modes.

<figure class="term term--keys" style="--cols: 110; --rows: 28" data-replay="../../assets/replays/vim.json" aria-label="Editing a prompt with vim motions, visual mode and undo" markdown="0"><pre class="term__screen" aria-hidden="true"></pre></figure>

In normal mode, several emacs-style keys take on their vim meanings:

| Key       | Vim normal                     | Insert / non-vim      |
| --------- | ------------------------------ | --------------------- |
| `Ctrl+U`  | Half-page up                   | Kill to start of line |
| `Ctrl+D`  | Half-page down                 | Delete forward        |
| `Ctrl+B`  | Page up                        | Back one character    |
| `Ctrl+F`  | Page down                      | Forward one character |
| `Ctrl+Y`  | Scroll up one line             | Yank                  |
| `Ctrl+E`  | Scroll down one line           | End of line           |
| `Ctrl+J`  | History next                   | Insert newline        |
| `Ctrl+K`  | History prev                   | Kill to end of line   |
| `Ctrl+R`  | Redo                           | History search        |
| `v` / `V` | Visual / visual-line selection | n/a                   |
| `Ctrl+A`  | Add to number                  | Start of line         |
| `Ctrl+X`  | Subtract from number           | `Ctrl+X Ctrl+E` chord |
| `Ctrl+W`  | No-op                          | Delete word backward  |

??? note "Everything vim mode supports in the prompt"

    - **Motions:** `h` `j` `k` `l`, `gj` `gk` (by display row), `w` `W` `b` `B` `e` `E`
      `ge` `gE`, `0` `^` `_` `+` `-` `|` `$` `g_`, `gg` `G` and `N%` (a line, by count or
      percentage), `{` `}` (paragraphs), `(` `)` (sentences), `%`, `go` (a byte offset),
      and find with `f` `F` `t` `T` repeated by `;` and `,`. Counts work on all of them,
      and they match Vim's edge cases: `cw` acts like `ce`, an empty line is a word, and
      `dw` on a line's last word stops at its end.
    - **Search:** `/` and `?` search the prompt, `n` and `N` repeat, and `*` and `#`
      search for the word under the cursor.
    - **Text objects:** `iw` `aw` `iW` `aW`, `is` `as` (sentences), `ip` `ap`
      (paragraphs), `i(` `a(` (also `b`), `i[` `a[`, `i{` `a{` (also `B`), `i<` `a<`,
      `it` `at`, and the quotes `i"` `a"`, `i'` `a'`, ``i` `` ``a` ``. They take counts
      (`2daw`, `d2i(`) and grow a visual selection when repeated (`viwiw`, `vi(i(`).
      `iq` `aq` take the nearest quote pair, `il` `al` the line, and `ic` `ac` the
      lines of the fenced code block around the cursor, without or with its fences.
      When the cursor is not inside one, the bracket objects and `ic` `ac` take the
      next one after it and the quote objects the next one on the line, and the
      cursor moves there.
    - **Visual:** `v` and `V`, `gv` to reselect the last selection, `o` to swap ends,
      and text objects. In `v` the cursor can rest on the line break, so `v$` and `vl`
      at the end of a line select it too. `d` `x` `c` `s` `y` `r` `J` `gJ` `p` `P` `U`
      `u` `~` `>` `<` act on the selection, `D` `X` `C` `S` `R` `Y` on its whole lines,
      `Ctrl+A` / `Ctrl+X` add to the first number of each selected line (a count sets
      the amount), and `.` repeats the command over the same amount of text from the
      cursor.
    - **Operators:** `d`, `c`, `y`, `gU`, `gu`, `g~`, `>` and `<` with any motion above
      or a text object, plus `dd` `cc` `yy` `gUU` `guu` `g~~` `>>` `<<`, `D` `C` `Y` (to
      the end of the line, as Neovim's `Y`), `x` `X` `s` `S`, `r`, `~`, `J` `gJ`, `p` `P`
      (with counts), `i` `a` `I` `A` `o` `O` `gi` `gI` (counts type the insert again),
      `u` and `Ctrl+R`, and `.` to repeat the last change. `>` and `<` shift lines by
      two spaces; `<` takes a tab as one shift.
    - **Numbers:** `Ctrl+A` and `Ctrl+X` add or subtract the count (default 1) to the
      number under or after the cursor: decimal (with a leading `-`), `0x` hex and
      `0b` binary. Zero padding and hex case are kept.
    - **Registers:** `"a` to `"z` before a yank, delete, change or put name a register;
      `"A` to `"Z` append to it. `"0` holds the last yank, `"_` discards, `".` puts the
      last inserted text, and `""`, `"+` and `"*` are the unnamed register, which the
      system clipboard mirrors. A named register leaves the clipboard as it was.
    - **Surround:** `ys`, `ds` and `cs`.
    - **Images:** `gf` on an image label views the image full screen.

Not supported yet: macros (`q`, `@`), marks in the prompt, `=`, replace mode (`R`
in normal mode), and blockwise visual (`Ctrl+V`).
A prompt visual selection scopes submit, steer and stash (`Ctrl+S`) to the
selection.

Yank / paste are mirrored with the system clipboard: `y` / `yy` / `d` / `x` push
to the clipboard, and `p` / `P` read from it. If the clipboard was updated
externally since your last yank, `p` pastes the external text (charwise);
otherwise vim's linewise flag from `yy` is preserved.

## Transcript

Focus the transcript with `Ctrl+W` then `h` / `j` / `k` / `l` / `p` / `w` (any
direction toggles). It shares the prompt's movement and selection keys. Editing
keys do nothing there.

| Key                               | Action                                                                                        |
| --------------------------------- | --------------------------------------------------------------------------------------------- |
| `Ctrl+C`                          | Go back to the prompt                                                                         |
| `Enter`                           | Fold or unfold the block (vim: `za` `zo` `zc` `zR` `zM`), or view the image under the cursor  |
| `O`                               | Open the block's full output: a tool's result, an agent's report or a background job's output |
| `Ctrl+click` (vim: `gf`)          | Open the link, email address, file path or image under the pointer                            |
| `[` / `]` plus a kind             | Previous / next block: `[[` any, `[u` user message, `[a` assistant message, `[t` tool call    |
| `Alt+Up` / `Alt+Down`             | Previous / next block                                                                         |
| `Alt+Shift+Up` / `Alt+Shift+Down` | Previous / next user message                                                                  |
| `/` / `?`                         | Search forward / backward. `n` and `N` repeat                                                 |
| `Ctrl+O` / `Tab`                  | Go back / forward through jumps                                                               |

Opening works in any block, such as messages, tool titles and bash commands. A
path opens if the file exists, and a `:line:col` suffix jumps there.

`Ctrl+End` jumps the transcript to the bottom and keeps it there as new output
arrives, from the prompt or the transcript, without moving focus. Vim users who
prefer a leader chord can add one:

```lua
smelt.keymap.set("n", "<leader>G", function() smelt.transcript.follow_tail() end)
```

Block jumps take counts and work with operators and visual mode (`3]u`,
`y]u`). The cursor lands at the start of the block's text and stays put when no
block lies that way. Add kinds with `smelt.transcript.block_kind`.

Searches are literal text. Wrap a word in `\<` and `\>` (what `*` and `#` search
for) to match it only as a whole word. `/nohl` clears the highlights.

??? note "Vim mode in the transcript"

    With vim enabled, `G`, `gg`, `{` `}`, the block motions and searches are jumps:
    `Ctrl+O` goes back to where the last one started, `Ctrl+I` or `Tab` forward again
    (both take counts), and `''` or ``` `` ``` toggles between the last two positions.
    `m` plus a letter sets a mark at the cursor and `'` or `` ` `` plus that letter
    jumps back to it.
    Without vim, `Ctrl+O` and `Tab` walk it while the transcript is focused. Plugins
    use `win:jump{ older = n }`, `{ newer = n }` or `{ previous = true }`.

    With vim enabled the transcript supports `h` `j` `k` `l`, `gj` `gk`, `w` `W` `b`
    `B` `e` `E` `ge` `gE`, `0` `^` `$`, `gg` `G`, `{` `}`, `(` `)`, `%`, find with `f` `F` `t`
    `T` repeated by `;` and `,`, and the screen-relative `H` `M` `L`, all with counts.
    `*` and `#` search for the word under the cursor. `v` / `V` start a visual
    selection (`gv` brings the last one back), and `y` takes a motion, a text object or
    `yy`; the yanked text flashes and the cursor stays at the start of what was yanked.
    Text objects reach across rows and take counts (`y2i(`, `yap`), and `"a` before a
    yank puts it in a register.
    `ic` selects the code of the fenced code block under the cursor, or else of the
    next one below, and `ac` the whole block, so `yic` copies the code and `yac` copies
    it as fenced markdown.
    `zz` `zt` `zb` put the cursor row in the middle, at the top or at the bottom of the
    screen. `Ctrl+B` / `Ctrl+F` / `Ctrl+U` / `Ctrl+D` / `Ctrl+Y` / `Ctrl+E` scroll the
    viewport.

## Command line (`:`)

Vim-style cmdline (`:q`, `:wq`, etc.) completes registered commands like nvim's
wildmenu. `Tab` fills in the best match and lists the others, best first. Each
step shows the selected match in the cmdline, and stepping past either end
returns to the text you typed. A single match completes without a list.

| Key                                                 | Action                                    |
| --------------------------------------------------- | ----------------------------------------- |
| `Tab`                                               | Complete, then next match                 |
| `Ctrl+N` / `Ctrl+J` / `↓` (list open)               | Next match                                |
| `Shift+Tab` / `Ctrl+P` / `Ctrl+K` / `↑` (list open) | Previous match                            |
| `Ctrl+Y` (list open)                                | Keep the match and close the list         |
| `Ctrl+E` / `Esc` (list open)                        | Restore the typed text and close the list |
| `↑` / `↓`                                           | Cmdline history                           |
| `Enter`                                             | Run command                               |
| `Esc` / `Ctrl+C`                                    | Close cmdline                             |
| `Ctrl+W`                                            | Delete word backward                      |
| `Ctrl+U`                                            | Clear cmdline                             |
| `Ctrl+A` / `Home`                                   | Beginning                                 |
| `Ctrl+E` / `End`                                    | End                                       |

## Completer (slash / file pickers)

The completer pops up when typing `/` (commands) or `@` (file references).

| Key                       | Action          |
| ------------------------- | --------------- |
| `Tab`                     | Accept          |
| `Enter`                   | Accept + submit |
| `↑` / `Ctrl+K` / `Ctrl+P` | Previous        |
| `↓` / `Ctrl+J` / `Ctrl+N` | Next            |
| `Esc` / `Ctrl+C`          | Cancel          |

## Dialogs and overlays

Dialogs, overlays and their panes belong to *keymap scopes*. A scope names a
part of the UI, declares its actions and binds default keys to them. Keys look
up the scopes around focus innermost first, then global bindings. A scope can
extend another one and inherit its keys: the read-only dialogs extend
`dialog`, so `ctrl+o` expands any of them. Every list is in the `list` scope,
and the filter input of a picker in `list.nav`, so one binding moves them
all.

Rebind or disable any default from your config. Your bindings win over the
defaults whatever the load order:

```lua
-- Delete sessions in /resume with ctrl+x only, keeping alt+d for the window manager.
smelt.keymap.unset("", "<M-d>", { scope = "resume" })

-- Close every read-only dialog with x as well as q.
smelt.keymap.set("n", "x", "close", { scope = "dialog.view" })

-- Run any Lua in a scope; return false to let the key fall through.
smelt.keymap.set("n", "S", function() smelt.cmd.run("stats") end, { scope = "diff" })
```

Modes follow the focused surface, for scoped and global bindings alike: with
Vim on, its Vim mode; otherwise a text input is in Insert and any other pane
in Normal, so Normal-mode letters never fire while you type. `F1` lists the keys of the scopes around
focus, and `smelt.keymap.scopes()` and `smelt.keymap.list()` return them all.

<!-- rumdl-disable -->
<!-- KEYMAP_SCOPES_BEGIN -->
<!-- Generated by the `keymap_scope_reference_is_current` test; run it with `SMELT_UPDATE_DOCS=1` to refresh. -->

??? note "`btw` - /btw dialog"

    Extends `dialog.view`.

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `tab` | all | `follow_up` | Move between the answers and the follow-up input |
    | `f` | normal | `fork` | Save the conversation and this chat as a new session |

??? note "`changelog` - Changelog"

    Extends `dialog.view`.

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `u` | normal | `upgrade` | Install the newest release |

??? note "`command_line` - Command and search input"

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `ctrl+y` | all | `accept` | Keep completion |
    | `ctrl+c` | all | `cancel` | Cancel completion or input |
    | `esc` | all | `cancel` | Cancel completion or input |
    | `backspace` | all | `close_empty` | Close empty input |
    | `ctrl+w` | all | `close_empty` | Close empty input |
    | `tab` | all | `complete` | Complete a command |
    | `down` | all | `next` | Next history entry or match |
    | `ctrl+j` | all | `next_match` | Next match |
    | `ctrl+n` | all | `next_match` | Next match |
    | `up` | all | `previous` | Previous history entry or match |
    | `ctrl+k` | all | `previous_match` | Previous match |
    | `ctrl+p` | all | `previous_match` | Previous match |
    | `shift+tab` | all | `previous_match` | Previous match |
    | `ctrl+e` | all | `revert` | Restore query |

??? note "`confirm` - Tool approval dialog"

    Extends `dialog`.

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `shift+tab` | all | `cycle_mode` | Switch to the next agent mode and, once it settles, approve the calls it allows |

??? note "`dialog` - Docked dialogs"

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | - | - | `close` | Close the dialog |
    | `ctrl+o` | all | `expand` | Toggle the expanded dialog layout |
    | `?` | normal | `keys` | Show this dialog's keys |

??? note "`dialog.view` - Read-only dialogs"

    Extends `dialog`.

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `q` | normal | `close` | Close the dialog |

??? note "`dialog.viewer` - Read-only content viewers"

    Extends `dialog.view`.

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |

??? note "`diff` - /diff viewer"

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `C` | normal | `amend` | Amend the last commit |
    | `alt+b` | normal | `base` | Change the comparison base |
    | `alt+2` | all | `branch` | Show the branch against its base |
    | `ctrl+c` | all | `close` | Close the viewer |
    | `esc` | all | `close` | Close the viewer |
    | `q` | normal | `close` | Close the viewer |
    | `c` | normal | `commit` | Commit the staged changes |
    | `backspace` | normal | `commits` | Go back to the commit list |
    | `Y` | normal | `copy` | Copy the paths or commit ids of the selected rows |
    | `X` | normal | `discard` | Discard changes to the selected files or hunks |
    | `X` | visual | `discard` | Discard changes to the selected files or hunks |
    | `F` | normal | `fetch` | Fetch and prune |
    | `alt+3` | all | `history` | Show commit history |
    | `]` | normal | `next_file` | Show the next file |
    | `ctrl+j` | normal | `next_file` | Show the next file |
    | `}` | normal | `next_hunk` | Jump to the next hunk |
    | `alt+j` | normal | `next_repo` | Show the next repository |
    | `tab` | normal | `next_view` | Show the next view |
    | `[` | normal | `prev_file` | Show the previous file |
    | `ctrl+k` | normal | `prev_file` | Show the previous file |
    | `{` | normal | `prev_hunk` | Jump to the previous hunk |
    | `alt+k` | normal | `prev_repo` | Show the previous repository |
    | `shift+tab` | normal | `prev_view` | Show the previous view |
    | `P` | normal | `pull` | Pull with rebase |
    | `p` | normal | `push` | Push the branch |
    | `r` | normal | `refresh` | Reload the view |
    | `alt+r` | normal | `revision` | Show a commit or revision |
    | `o` | normal | `source` | Open source in the working tree |
    | `s` | normal | `stage` | Stage the selected files, or the selected hunks of the patch |
    | `s` | visual | `stage` | Stage the selected files, or the selected hunks of the patch |
    | `alt+1` | all | `status` | Show the working tree status |
    | `alt+w` | all | `switch_pane` | Switch between the file list and the diff |
    | `-` | normal | `toggle_stage` | Stage or unstage the selected files or hunks |
    | `-` | visual | `toggle_stage` | Stage or unstage the selected files or hunks |
    | `u` | normal | `unstage` | Unstage the selected files, or the selected hunks of the patch |
    | `u` | visual | `unstage` | Unstage the selected files, or the selected hunks of the patch |

??? note "`diff.files` - /diff file list"

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `h` | all | `collapse` | Collapse the folder, or select its parent |
    | `left` | all | `collapse` | Collapse the folder, or select its parent |
    | `l` | all | `expand` | Expand the folder, or open the file |
    | `right` | all | `expand` | Expand the folder, or open the file |
    | `enter` | all | `open` | Open the selected row, or toggle the folder |
    | `space` | all | `open` | Open the selected row, or toggle the folder |

??? note "`diff.preview` - /diff patch view"

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `enter` | normal | `fold` | Fold or unfold the hunk or file under the cursor |
    | `H` | normal | `pan_left` | Scroll the patch left |
    | `shift+left` | all | `pan_left` | Scroll the patch left |
    | `L` | normal | `pan_right` | Scroll the patch right |
    | `shift+right` | all | `pan_right` | Scroll the patch right |

??? note "`editor` - Editable text: plugin editor windows, and the prompt"

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `backspace` | insert | `backspace` | Delete the character before the cursor |
    | `shift+backspace` | insert | `backspace` | Delete the character before the cursor |
    | `alt+>` | insert | `buffer_end` | Move to the end |
    | `cmd+down` | insert | `buffer_end` | Move to the end |
    | `alt+<` | insert | `buffer_start` | Move to the start |
    | `cmd+up` | insert | `buffer_start` | Move to the start |
    | `alt+c` | insert | `capitalize_word` | Capitalize the word |
    | `cmd+c` | insert | `copy` | Copy the selection |
    | `cmd+x` | insert | `cut` | Cut the selection |
    | `ctrl+d` | insert | `delete_char` | Delete the character under the cursor |
    | `delete` | insert | `delete_char` | Delete the character under the cursor |
    | `cmd+backspace` | insert | `delete_to_line_start` | Delete to the start of the line |
    | `alt+backspace` | insert | `delete_word_backward` | Delete the word before the cursor |
    | `ctrl+backspace` | insert | `delete_word_backward` | Delete the word before the cursor |
    | `alt+d` | insert | `delete_word_forward` | Delete the word after the cursor |
    | `alt+delete` | insert | `delete_word_forward` | Delete the word after the cursor |
    | `alt+l` | insert | `downcase_word` | Lowercase the word |
    | `ctrl+d` | normal | `half_page_down` | Move down half a page |
    | `ctrl+d` | visual | `half_page_down` | Move down half a page |
    | `ctrl+u` | normal | `half_page_up` | Move up half a page |
    | `ctrl+u` | visual | `half_page_up` | Move up half a page |
    | - | - | `indented_newline` | Insert a newline with the current indent |
    | - | - | `insert_tab` | Insert a tab |
    | `ctrl+k` | insert | `kill_line_end` | Cut to the end of the line |
    | `ctrl+u` | insert | `kill_line_start` | Cut to the start of the line |
    | `cmd+right` | insert | `line_end` | Move to the end of the line |
    | `ctrl+e` | insert | `line_end` | Move to the end of the line |
    | `end` | insert | `line_end` | Move to the end of the line |
    | `cmd+left` | insert | `line_start` | Move to the start of the line |
    | `ctrl+a` | insert | `line_start` | Move to the start of the line |
    | `home` | insert | `line_start` | Move to the start of the line |
    | `ctrl+n` | all | `move_down` | Move down a line |
    | `down` | insert | `move_down` | Move down a line |
    | `ctrl+b` | insert | `move_left` | Move left |
    | `left` | insert | `move_left` | Move left |
    | `ctrl+f` | insert | `move_right` | Move right |
    | `right` | insert | `move_right` | Move right |
    | `ctrl+p` | all | `move_up` | Move up a line |
    | `up` | insert | `move_up` | Move up a line |
    | `ctrl+j` | insert | `newline` | Insert a newline |
    | `enter` | insert | `newline` | Insert a newline |
    | `shift+enter` | insert | `newline` | Insert a newline |
    | `ctrl+f` | normal | `page_down` | Move down a page |
    | `ctrl+f` | visual | `page_down` | Move down a page |
    | `ctrl+v` | insert | `page_down` | Move down a page |
    | `pgdn` | insert | `page_down` | Move down a page |
    | `alt+v` | insert | `page_up` | Move up a page |
    | `ctrl+b` | normal | `page_up` | Move up a page |
    | `ctrl+b` | visual | `page_up` | Move up a page |
    | `pgup` | insert | `page_up` | Move up a page |
    | `cmd+v` | insert | `paste` | Paste from the clipboard |
    | `alt+_` | insert | `redo` | Redo |
    | `cmd+Z` | insert | `redo` | Redo |
    | `ctrl+e` | normal | `scroll_line_down` | Scroll down a line |
    | `ctrl+e` | visual | `scroll_line_down` | Scroll down a line |
    | `ctrl+y` | normal | `scroll_line_up` | Scroll up a line |
    | `ctrl+y` | visual | `scroll_line_up` | Scroll up a line |
    | `shift+down` | insert | `select_down` | Extend the selection down a line |
    | `shift+down` | normal | `select_down` | Extend the selection down a line |
    | `shift+left` | insert | `select_left` | Extend the selection left |
    | `shift+left` | normal | `select_left` | Extend the selection left |
    | `shift+end` | insert | `select_line_end` | Extend the selection to the end of the line |
    | `shift+end` | normal | `select_line_end` | Extend the selection to the end of the line |
    | `shift+home` | insert | `select_line_start` | Extend the selection to the start of the line |
    | `shift+home` | normal | `select_line_start` | Extend the selection to the start of the line |
    | `shift+right` | insert | `select_right` | Extend the selection right |
    | `shift+right` | normal | `select_right` | Extend the selection right |
    | `shift+up` | insert | `select_up` | Extend the selection up a line |
    | `shift+up` | normal | `select_up` | Extend the selection up a line |
    | `alt+shift+left` | insert | `select_word_backward` | Extend the selection to the previous word |
    | `alt+shift+left` | normal | `select_word_backward` | Extend the selection to the previous word |
    | `ctrl+shift+left` | insert | `select_word_backward` | Extend the selection to the previous word |
    | `ctrl+shift+left` | normal | `select_word_backward` | Extend the selection to the previous word |
    | `alt+shift+right` | insert | `select_word_forward` | Extend the selection to the next word |
    | `alt+shift+right` | normal | `select_word_forward` | Extend the selection to the next word |
    | `ctrl+shift+right` | insert | `select_word_forward` | Extend the selection to the next word |
    | `ctrl+shift+right` | normal | `select_word_forward` | Extend the selection to the next word |
    | `cmd+z` | insert | `undo` | Undo |
    | `ctrl+_` | insert | `undo` | Undo |
    | `alt+u` | insert | `upcase_word` | Uppercase the word |
    | `alt+b` | insert | `word_backward` | Move to the previous word |
    | `alt+left` | insert | `word_backward` | Move to the previous word |
    | `alt+f` | insert | `word_forward` | Move to the next word |
    | `alt+right` | insert | `word_forward` | Move to the next word |
    | `ctrl+y` | insert | `yank` | Paste the last cut text |
    | `alt+y` | insert | `yank_pop` | Replace the pasted text with an older cut |

??? note "`file.edit` - File editor"

    Extends `editor`.

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `alt+a` | all | `ask` | Insert lines in prompt |
    | `alt+q` | all | `close` | Close file |
    | `alt+D` | all | `discard` | Discard edits and close |
    | - | - | `ex` | Run file command |
    | `enter` | insert | `indented_newline` | Insert a newline with the current indent |
    | `tab` | insert | `insert_tab` | Insert a tab |
    | `alt+p` | all | `pin` | Toggle sidebar |
    | `ctrl+s` | all | `save` | Save file |

??? note "`file.view` - File viewer"

    Extends `viewer`.

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `a` | normal | `ask` | Insert selected lines in prompt |
    | `a` | visual | `ask` | Insert selected lines in prompt |
    | `q` | normal | `close` | Close file |
    | `i` | normal | `edit` | Edit file |
    | - | - | `ex` | Run file command |
    | `o` | normal | `external` | Open externally |
    | `p` | normal | `pin` | Toggle sidebar |

??? note "`file_finder` - /files and /search pickers"

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `ctrl+c` | all | `close` | Close the picker |
    | `esc` | all | `close` | Close the picker |
    | `enter` | all | `open` | Open the selected result |

??? note "`help` - Keys"

    Extends `dialog.viewer`.

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `tab` | normal | `toggle_all` | Switch between the focused surface's keys and all keys |

??? note "`image_viewer` - Image viewer"

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `ctrl+c` | all | `close` | Close image |
    | `esc` | all | `close` | Close image |
    | `q` | all | `close` | Close image |
    | `down` | all | `down` | Pan down |
    | `f` | all | `fit` | Fit to screen |
    | `left` | all | `left` | Pan left |
    | `right` | all | `right` | Pan right |
    | `up` | all | `up` | Pan up |
    | `+` | all | `zoom_in` | Zoom in |
    | `=` | all | `zoom_in` | Zoom in |
    | `-` | all | `zoom_out` | Zoom out |

??? note "`input` - Text inputs of dialogs and pickers"

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `backspace` | all | `backspace` | Delete the character before the cursor |
    | `shift+backspace` | all | `backspace` | Delete the character before the cursor |
    | `delete` | all | `delete_char` | Delete the character under the cursor |
    | `alt+backspace` | all | `delete_word_backward` | Delete the word before the cursor |
    | `ctrl+backspace` | all | `delete_word_backward` | Delete the word before the cursor |
    | `ctrl+w` | all | `delete_word_backward` | Delete the word before the cursor |
    | `alt+delete` | all | `delete_word_forward` | Delete the word after the cursor |
    | `ctrl+delete` | all | `delete_word_forward` | Delete the word after the cursor |
    | `ctrl+k` | all | `kill_line_end` | Delete to the end of the line |
    | `ctrl+u` | all | `kill_line_start` | Delete to the start of the line |
    | `ctrl+e` | all | `line_end` | Move to the end of the line |
    | `end` | all | `line_end` | Move to the end of the line |
    | `ctrl+a` | all | `line_start` | Move to the start of the line |
    | `home` | all | `line_start` | Move to the start of the line |
    | `left` | all | `move_left` | Move left |
    | `right` | all | `move_right` | Move right |
    | `cmd+Z` | all | `redo` | Redo the last undone edit |
    | `cmd+a` | all | `select_all` | Select all text |
    | `shift+left` | all | `select_left` | Extend the selection left |
    | `shift+end` | all | `select_line_end` | Extend the selection to the end of the line |
    | `shift+home` | all | `select_line_start` | Extend the selection to the start of the line |
    | `shift+right` | all | `select_right` | Extend the selection right |
    | `alt+shift+left` | all | `select_word_backward` | Extend the selection to the previous word |
    | `ctrl+shift+left` | all | `select_word_backward` | Extend the selection to the previous word |
    | `alt+shift+right` | all | `select_word_forward` | Extend the selection to the next word |
    | `ctrl+shift+right` | all | `select_word_forward` | Extend the selection to the next word |
    | `enter` | all | `submit` | Submit the text |
    | `cmd+z` | all | `undo` | Undo the last edit |
    | `ctrl+_` | all | `undo` | Undo the last edit |
    | `alt+left` | all | `word_backward` | Move to the previous word |
    | `ctrl+left` | all | `word_backward` | Move to the previous word |
    | `alt+right` | all | `word_forward` | Move to the next word |
    | `ctrl+right` | all | `word_forward` | Move to the next word |

??? note "`inspector` - Inspector (debug menu)"

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `ctrl+c` | all | `close` | Close the inspector |
    | `esc` | all | `close` | Close the inspector |
    | `q` | normal | `close` | Close the inspector |
    | `tab` | all | `next` | Show the next tab |
    | `shift+tab` | all | `prev` | Show the previous tab |

??? note "`list` - Lists"

    Extends `list.nav`.

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `home` | all | `first` | Select the first item |
    | `end` | all | `last` | Select the last item |
    | `j` | normal | `next` | Select the next item |
    | `k` | normal | `prev` | Select the previous item |
    | `enter` | all | `submit` | Choose the selected item |

??? note "`list.nav` - Lists driven from an input"

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `ctrl+d` | all | `half_down` | Move the selection down half a page |
    | `ctrl+u` | all | `half_up` | Move the selection up half a page |
    | `ctrl+j` | all | `next` | Select the next item |
    | `ctrl+n` | all | `next` | Select the next item |
    | `down` | all | `next` | Select the next item |
    | `pgdn` | all | `page_down` | Move the selection down a page |
    | `pgup` | all | `page_up` | Move the selection up a page |
    | `ctrl+k` | all | `prev` | Select the previous item |
    | `ctrl+p` | all | `prev` | Select the previous item |
    | `up` | all | `prev` | Select the previous item |

??? note "`messages` - /messages dialog"

    Extends `dialog.view`.

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `c` | normal | `clear` | Clear recorded messages and close |

??? note "`modal` - Centered modals with action buttons"

    Extends `dialog`.

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `ctrl+c` | all | `close` | Close the dialog |
    | `esc` | all | `close` | Close the dialog |
    | `q` | normal | `close` | Close the dialog |
    | `right` | all | `next` | Select the next button |
    | `tab` | all | `next` | Select the next button |
    | `left` | all | `prev` | Select the previous button |
    | `shift+tab` | all | `prev` | Select the previous button |
    | `enter` | all | `submit` | Choose the selected button |

??? note "`output` - Output viewer"

    Extends `dialog.view`.

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `y` | normal | `copy` | Copy the whole output |

??? note "`picker` - Pickers"

    Extends `list.nav`.

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `ctrl+c` | all | `dismiss` | Close picker |
    | `esc` | all | `dismiss` | Close picker |
    | `enter` | all | `submit` | Accept selection |

??? note "`picker.prompt` - Pickers filtering the prompt"

    Extends `picker`.

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `tab` | all | `complete` | Complete the selection |

??? note "`program` - Windows that run a program"

    Extends `viewer`.

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `ctrl+\ ctrl+n` | terminal | `browse` | Browse the output of the program |
    | `enter` | normal | `resume` | Go back to the program |
    | `i` | normal | `resume` | Go back to the program |

??? note "`program.view` - The output of a program opened over the session"

    Extends `program`.

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `q` | normal | `close` | Go back to the program, or close once it ended |
    | `ctrl+x` | normal | `stop` | Stop the program |

??? note "`prompt` - The prompt"

    Extends `editor`.

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `ctrl+right` | insert | `` | Accept the next part of the suggestion |
    | `esc` | all | `` | Dismiss notice |
    | `esc` | insert | `` | Dismiss the suggestion |
    | `tab` | insert | `` | Accept the suggestion |
    | `ctrl+x ctrl+e` | insert | `edit_in_editor` | Edit the prompt full screen |
    | `ctrl+j` | normal | `history_next` | Recall the next prompt |
    | `ctrl+j` | visual | `history_next` | Recall the next prompt |
    | `ctrl+k` | normal | `history_prev` | Recall the previous prompt |
    | `ctrl+k` | visual | `history_prev` | Recall the previous prompt |
    | `ctrl+c` | all | `interrupt` | Clear the prompt, else cancel the work in progress, else quit |
    | `cmd+v` | insert | `paste_image` | Paste an image from the clipboard |
    | `ctrl+s` | all | `stash` | Stash the prompt, or restore the stash |
    | `ctrl+enter` | insert | `steer` | Send the prompt to the current turn |
    | `ctrl+enter` | visual | `steer` | Send the prompt to the current turn |
    | `ctrl+q` | insert | `steer` | Send the prompt to the current turn |
    | `ctrl+q` | visual | `steer` | Send the prompt to the current turn |
    | `enter` | insert | `submit` | Send the prompt, or queue it while a turn runs |
    | - | - | `view_image` | View the image under the cursor full screen |

??? note "`ps` - Processes"

    Extends `dialog.view`.

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `alt+d` | all | `kill` | Stop the selected process |
    | `ctrl+x` | all | `kill` | Stop the selected process |
    | `dd` | normal | `kill` | Stop the selected process |
    | `x` | all | `kill` | Stop the selected process |
    | `ctrl+r` | all | `refresh` | Refresh the list |

??? note "`ps.logs` - Process output"

    Extends `dialog.view`.

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `x` | all | `kill` | Stop the process |
    | `ctrl+r` | all | `refresh` | Refresh the output |

??? note "`resume` - /resume session picker"

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `ctrl+c` | all | `close` | Close the picker |
    | `esc` | all | `close` | Close the picker |
    | `alt+d` | all | `delete` | Delete the selected session |
    | `ctrl+x` | all | `delete` | Delete the selected session |
    | `enter` | all | `open` | Resume the selected session |
    | `ctrl+w` | all | `toggle_workspace` | Switch between this project and all projects |

??? note "`session.info` - /session viewer"

    Extends `dialog.view`.

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `y` | normal | `copy` | Copy session metadata |
    | `c` | normal | `copy_id` | Copy the session id |

??? note "`snake` - /snake game"

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `ctrl+c` | all | `close` | Close the game |
    | `esc` | all | `close` | Close the game |
    | `q` | all | `close` | Close the game |
    | `down` | all | `down` | Steer down |
    | `j` | all | `down` | Steer down |
    | `h` | all | `left` | Steer left |
    | `left` | all | `left` | Steer left |
    | `space` | all | `restart` | Start a new game |
    | `l` | all | `right` | Steer right |
    | `right` | all | `right` | Steer right |
    | `k` | all | `up` | Steer up |
    | `up` | all | `up` | Steer up |

??? note "`subagents` - /subagents viewer"

    Extends `dialog.view`.

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `alt+d` | all | `stop` | Stop the selected agent |
    | `ctrl+x` | all | `stop` | Stop the selected agent |
    | `tab` | all | `switch_pane` | Switch between the run list and its transcript |

??? note "`subagents.runs` - /subagents run list"

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `dd` | normal | `stop` | Stop the selected agent |

??? note "`subagents.transcript` - /subagents transcript"

    Extends `dialog.view`.

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `ctrl+c` | all | `close` | Close the viewer |
    | `ctrl+x` | all | `stop` | Stop the agent |

??? note "`transcript` - The transcript"

    Extends `viewer`.

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `enter` | all | `` | view the image under the cursor |
    | `esc` | all | `` | Dismiss notice |
    | - | - | `fold_all` | Fold every block |
    | - | - | `fold_close` | Fold the block under the cursor |
    | - | - | `fold_open` | Unfold the block under the cursor |
    | - | - | `fold_toggle` | Fold or unfold the block under the cursor |
    | `ctrl+c` | all | `leave` | Go back to the prompt |
    | - | - | `unfold_all` | Unfold every block |
    | - | - | `view_image` | View the image under the cursor full screen |

??? note "`usage` - Usage"

    Extends `dialog.view`.

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `u` | normal | `redeem` | Use a usage limit reset |
    | `ctrl+r` | all | `refresh` | Refresh provider usage |
    | `r` | normal | `refresh` | Refresh provider usage |

??? note "`version` - Version"

    Extends `dialog.view`.

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `c` | normal | `changelog` | Show release notes |
    | `y` | normal | `copy` | Copy the build identity |
    | `u` | normal | `upgrade` | Install the newest release |

??? note "`viewer` - Read-only text: previews, logs and other text windows"

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `alt+>` | normal | `buffer_end` | Move to the end |
    | `cmd+down` | normal | `buffer_end` | Move to the end |
    | `alt+<` | normal | `buffer_start` | Move to the start |
    | `cmd+up` | normal | `buffer_start` | Move to the start |
    | `cmd+c` | normal | `copy` | Copy the selection |
    | `ctrl+d` | normal | `half_page_down` | Move down half a page |
    | `ctrl+u` | normal | `half_page_up` | Move up half a page |
    | `cmd+right` | normal | `line_end` | Move to the end of the line |
    | `end` | normal | `line_end` | Move to the end of the line |
    | `cmd+left` | normal | `line_start` | Move to the start of the line |
    | `home` | normal | `line_start` | Move to the start of the line |
    | `ctrl+n` | normal | `move_down` | Move down a line |
    | `down` | normal | `move_down` | Move down a line |
    | `left` | normal | `move_left` | Move left |
    | `right` | normal | `move_right` | Move right |
    | `ctrl+p` | normal | `move_up` | Move up a line |
    | `up` | normal | `move_up` | Move up a line |
    | `ctrl+f` | normal | `page_down` | Move down a page |
    | `pgdn` | normal | `page_down` | Move down a page |
    | `ctrl+b` | normal | `page_up` | Move up a page |
    | `pgup` | normal | `page_up` | Move up a page |
    | `ctrl+e` | normal | `scroll_line_down` | Scroll down a line |
    | `ctrl+y` | normal | `scroll_line_up` | Scroll up a line |
    | `shift+down` | normal | `select_down` | Extend the selection down a line |
    | `shift+left` | normal | `select_left` | Extend the selection left |
    | `shift+end` | normal | `select_line_end` | Extend the selection to the end of the line |
    | `shift+home` | normal | `select_line_start` | Extend the selection to the start of the line |
    | `shift+right` | normal | `select_right` | Extend the selection right |
    | `shift+up` | normal | `select_up` | Extend the selection up a line |
    | `alt+shift+left` | normal | `select_word_backward` | Extend the selection to the previous word |
    | `ctrl+shift+left` | normal | `select_word_backward` | Extend the selection to the previous word |
    | `alt+shift+right` | normal | `select_word_forward` | Extend the selection to the next word |
    | `ctrl+shift+right` | normal | `select_word_forward` | Extend the selection to the next word |
    | `alt+b` | normal | `word_backward` | Move to the previous word |
    | `alt+left` | normal | `word_backward` | Move to the previous word |
    | `alt+f` | normal | `word_forward` | Move to the next word |
    | `alt+right` | normal | `word_forward` | Move to the next word |

??? note "`worktree.status` - /worktree viewer"

    Extends `dialog.view`.

    | Key | Mode | Action | Description |
    | --- | ---- | ------ | ----------- |
    | `y` | normal | `copy` | Copy worktree status |
<!-- KEYMAP_SCOPES_END -->
<!-- rumdl-enable -->

## Esc chords

Bindings that start with `Esc` are treated as a chord: press `Esc`, then the
next key within the chord window to complete it. Define your own chords (any
length) with `smelt.keymap.set`; see the
[Themes and keymaps](../customize/appearance.md#keymaps).

The built-in `Esc Esc` does the first that applies: dismiss the notification,
unqueue messages, jump to the latest output, cancel active work, or rewind.

## Custom keybindings

Bind any chord from Lua with `smelt.keymap.set(mode, chord, handler)`. Modes are
`"n"`, `"i"`, `"v"`, `"t"` while typing into a
[program](../extend/ui.md#programs-in-windows), or `""` (every mode but `"t"`). Examples ship with the distribution.
See [`mode_keybinds.lua`](https://github.com/leonardcser/smelt/blob/main/docs/lua-examples/mode_keybinds.lua) and
[`esc_chord.lua`](https://github.com/leonardcser/smelt/blob/main/runtime/lua/smelt/plugins/esc_chord.lua) for working patterns.

## Terminal setup

Some terminals and multiplexers need a little configuration for modified `Enter`
keys and `Cmd` bindings.

Ghostty:

```conf
keybind = shift+enter=csi:13;2u
keybind = ctrl+enter=csi:13;5u
keybind = cmd+z=csi:122;9u
keybind = cmd+shift+z=csi:122;10u
```

The `cmd+z` bindings send CSI-u sequences that keep the `Cmd` and `Shift`
modifiers. Without them, terminals may send `Esc z`, which smelt cannot tell
apart from `Alt+Z`.

tmux:

```tmux
set -s extended-keys always
set -s extended-keys-format csi-u
```
