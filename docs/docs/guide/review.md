---
title: "Review changes"
description: "Review, stage, commit and push changes in smelt's diff viewer, compare a branch with its base and browse the commit history without leaving the terminal."
---

# Review changes

`/diff` shows what changed in the working tree. Stage, commit and push from the
same viewer, or switch to the branch or the commit history:

<figure class="term term--keys" style="--cols: 110; --rows: 30" data-replay="../../assets/replays/diff.json" aria-label="Reviewing the working tree changes with /diff" markdown="0"><pre class="term__screen" aria-hidden="true"></pre></figure>

| Command                      | Shows                                                                        |
| ---------------------------- | ---------------------------------------------------------------------------- |
| `/diff`                      | Staged, unstaged and untracked files                                         |
| `/diff --branch` (`-b`)      | The commits of this branch, compared with `main`                             |
| `/diff --base <base>`        | The same, compared with another base                                         |
| `/diff main..feature`        | One branch against another, without a checkout. Either side can be left out. |
| `/diff --history`            | The commit history                                                           |
| `/diff <revision>`           | One commit                                                                   |
| `/diff -- crates/tui '*.rs'` | Only changes to these paths. Combine it with any of these.                   |

In your shell, `smelt diff` opens the same viewer without an agent and takes the same options.

## Keys

| Key                       | Action                                                |
| ------------------------- | ----------------------------------------------------- |
| `Tab` / `Shift+Tab`       | Next / previous view: changes, branch, history        |
| `Ctrl+W` then `h` / `l`   | Go to the files / the diff                            |
| `[` / `]`                 | Previous / next file                                  |
| `{` / `}`                 | Previous / next hunk                                  |
| `s` / `u`                 | Stage / unstage the selected files, folder or hunks   |
| `-`                       | Stage what is unstaged, unstage what is staged        |
| `X`                       | Discard the selected changes                          |
| `c` / `C`                 | Commit the staged changes / amend the last commit     |
| `p` / `P` / `F`           | Push / pull with rebase / fetch                       |
| `Enter`                   | Open a file, fold a folder or show the unchanged code |
| `v` / `V`, then `y`       | Select and copy                                       |
| `Alt+B` / `Alt+R`         | Choose the base / a revision                          |
| `Alt+J` / `Alt+K`         | Next / previous repository, with several projects     |
| `r`                       | Refresh                                               |
| `q` / `Esc` / `Ctrl+C`    | Close                                                 |

Vim motions work in both panes. You can also click a view, a file or a folder,
and drag the divider. The `diff` scope in
[Keybindings](../reference/keybindings.md#keys-by-scope) has every key.

## Stage and commit

Files are listed as `unstaged` or `staged`, and a file with both kinds of changes
is in both. Staging a folder includes everything in it, even when it is folded, and
never changes the files themselves.

The viewer does not follow changes made elsewhere. Press `r` first if a file may
have changed: staging takes its current contents, not the ones shown. If a refresh
fails, the old view stays, marked `stale - r refresh`.

`c` opens Git's own editor over the viewer for the message. If Git or a hook rejects the
commit, the page stays open so you can read why, and `Esc` goes back to the viewer.

A commit always includes everything staged, even when you limited the view to some
paths.

## Compare a branch

The branch view lists the commits that are in `HEAD` but not in the base
(`base..HEAD`). The base is `main`, or else `master`. It ignores the upstream and
never fetches on its own.

**Combined changes** shows the whole branch as one patch, from where it left the
base. Uncommitted files are not in it.

## Browse the history

`Enter` on a commit opens its files, and `Backspace` goes back to the list. Choose
**load older commits** at the end for more. The list keeps to the `HEAD` it was
loaded with until you refresh. A merge commit is compared with its first parent.
Past commits are read-only.
