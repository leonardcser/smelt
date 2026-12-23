---
title: "Move through the conversation"
description: "The smelt transcript works like an editor: move a cursor through it, jump between messages, search, select and copy, with or without Vim keys."
---

# Move through the conversation

The conversation works like a file in an editor. It has a cursor, and the keys that move it are
those of the prompt, with or without [Vim mode](../reference/keybindings.md#vim-mode).

`Alt+Shift+Up` goes from the prompt to your last message, and `Ctrl+W` then `k` puts the cursor
in the conversation. `Ctrl+C` goes back to the prompt.

<figure class="term term--keys" style="--cols: 110; --rows: 28" data-replay="../../assets/replays/vim.json" aria-label="Jumping into the transcript, searching for a function, yanking its name and pasting it into the prompt" markdown="0"><pre class="term__screen" aria-hidden="true"></pre></figure>

## Jump

| To...                        | Keys                                                              |
| ---------------------------- | ----------------------------------------------------------------- |
| Your last or next message    | `Alt+Shift+Up` / `Alt+Shift+Down`                                 |
| The last or next block       | `Alt+Up` / `Alt+Down`                                             |
| A kind of block, in Vim mode | `[` or `]`, then a letter: `u` user, `a` assistant, `t` tool call |
| Back or forward              | `Ctrl+O` / `Tab`                                                  |
| The end, and follow it       | `Ctrl+End`                                                        |

## Search

Press `/` and type. `n` and `N` go through the matches, `?` searches backward and `/nohl` clears
the highlights. `\<word\>` matches whole words only.

## Copy

- **With the mouse:** drag to select. Double-click takes a word, triple-click a line.
- **With the keyboard:** hold `Shift` and use the arrow keys, then press `Cmd+C`.
- **In Vim mode:** `y` with any motion. `yiw` copies a word, `yic` the code of the code block
  and `y]u` everything up to your next message.
- **A whole message:** `/copy`. It takes a role and a count.

```
/copy --role assistant 2
/copy --headers 1
```

## Fold and open

`Enter` folds or unfolds a block, and `O` opens its full output.

`Ctrl+click`, or `gf` in Vim mode, opens the link, [file](files.md) or image under the cursor. In
a file, `a` closes it and puts the line you are on into your prompt, so you can ask about it.

All keys are in [Keybindings](../reference/keybindings.md#transcript).
