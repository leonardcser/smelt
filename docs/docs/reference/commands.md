---
title: "Slash commands reference"
description: "All built-in smelt slash commands, with descriptions."
---

# Commands

Type `/` to open the command picker with fuzzy search. Add your own with
[Custom commands](../customize/commands.md).

## Built-in commands

From another terminal, `smelt session get <id> commands` lists the commands you
can run with [local control](../guide/control.md). For example, use
`smelt session run <id> reasoning high`. `session send` sends text only.

| Command                                                                | Description                                                                                                  |
| ---------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------ |
| `/goal [objective|subcommand]`                                         | Create, inspect, pause, resume, block, complete, or clear a persistent session goal                          |
| `/clear`, `/new`                                                       | Start a new conversation                                                                                     |
| `/rewind`                                                              | Rewind to a previous turn (same as `Esc Esc`)                                                                |
| `/resume`                                                              | Resume a saved session                                                                                       |
| `/diff [--branch] [--base <base>] [--history] [revision] [-- path...]` | Review working changes, branch commits, history, or one revision                                             |
| `/open [PATH[:LINE[:COLUMN]]]`                                         | [View a file](../guide/prompts.md#find-and-open-files)                                                       |
| `/edit [PATH[:LINE[:COLUMN]]]`                                         | Edit or create a file                                                                                        |
| `/files [--git] [query]`                                               | Find files by name and open them in your editor                                                              |
| `/search [--git] [--regex] [query]`                                    | Search file contents and open matches in your editor                                                         |
| `/session`                                                             | Show session, worktree, model, usage, and history metadata                                                   |
| `/compact [instructions]`                                              | Summarize older history now and choose what to keep (smelt also does this automatically)                     |
| `/fork`, `/branch`                                                     | Fork the current session                                                                                     |
| `/export`                                                              | Export conversation; prompts for clipboard or file                                                           |
| `/copy [--role ROLE] [--headers] [N]`                                  | Copy the newest matching conversation messages to the system clipboard                                       |
| `/yank ...`                                                            | Alias for `/copy`                                                                                            |
| `/mode NAME`                                                           | Select a registered agent mode                                                                               |
| `/projects [add\|remove PATH]`                                         | Pick, add or remove a project                                                                                |
| `/access [add\|read\|remove PATH]`                                     | Grant or revoke directory access without changing projects                                                   |
| `/model [provider/model]`                                              | Switch model (opens picker if no name given)                                                                 |
| `/fast [on|off|toggle]`                                                | Toggle accelerated inference when the active model supports it                                               |
| `/theme [name]`                                                        | Preview a bundled UI and syntax theme for this session                                                       |
| `/color [name]`                                                        | Pick or set a session color. Use `/color default` to clear the override.                                     |
| `/stats`                                                               | Show token usage statistics                                                                                  |
| `/context`                                                             | Show context usage as a colored grid                                                                         |
| `/usage`, `/cost`                                                      | Show session cost and active-provider usage limits                                                           |
| `/thinking [mode]`                                                     | Set thinking block presentation: `open`, `close`, `peek`, `toggle`                                           |
| `/reasoning [level]`                                                   | Pick a model-supported reasoning effort, or set one explicitly                                               |
| `/ps`                                                                  | Show running and finished background commands, read their output, stop them                                  |
| `/shell [command]`                                                     | Open a shell, or [run a command in one](../guide/prompts.md#run-a-shell-command-yourself) (also `:!command`) |
| `/subagents`                                                           | Watch live transcripts of running agents and stop them                                                       |
| `/notify [once|on|off|clear|status]`                                   | Override turn-end terminal notifications for this session                                                    |
| `/history`                                                             | Fuzzy-search prompt history (also `Ctrl+R`)                                                                  |
| `/nohl`                                                                | Clear active search highlights                                                                               |
| `/messages`                                                            | Show recorded errors, warnings, and notices                                                                  |
| `/skills`                                                              | Show loaded skills and their source locations                                                                |
| `/mcp`                                                                 | Show MCP servers, lifecycle state, and tool names                                                            |
| `/worktree [name] [--base ref]`                                        | Pick, create, or enter a managed git worktree                                                                |
| `/wt [name] [-b ref]`                                                  | Alias for `/worktree`                                                                                        |
| `/cwd [path]`                                                          | Show or switch the working directory                                                                         |
| `/workspace [add|remove] [path]`                                       | Switch between, add or remove projects in this session                                                       |
| `/access [add|read|remove] [path]`                                     | Grant or revoke access to directories without adding projects                                                |
| `/help`                                                                | Show keybindings (also `F1`)                                                                                 |
| `/docs`                                                                | Open the smelt documentation in your browser                                                                 |
| `/tip`                                                                 | Show a discovery tip, even when automatic tips are off                                                       |
| `/control [on\|off]`                                                   | Show or change [local session control](../guide/control.md) until smelt exits                                |
| `/btw <question>`                                                      | Ask a side question in a dialog; `Tab` follows up, `f` saves it as a new session                             |
| `/brief [scope] [focus]`                                               | Summarize planned or completed changes compactly                                                             |
| `/handoff [focus]`                                                     | Write a continuation handoff for another agent                                                               |
| `/reflect [focus]`                                                     | Step back and rethink recent changes before moving on                                                        |
| `/simplify [focus]`                                                    | Review changed code for reuse, quality, and efficiency                                                       |
| `/trust`                                                               | Trust the current project's `.smelt/` content                                                                |
| `/reload`                                                              | Reload Lua config, prompt inputs, and the active model's context-window limit without restarting (also `F5`) |
| `/version`                                                             | Show the running build identity as a notification                                                            |
| `/changelog`                                                           | Open the release notes of recent smelt releases                                                              |
| `/upgrade [check\|status]`                                             | Update smelt, check for updates, or view installation progress                                               |
| `/restart [now\|all\|cancel]`                                          | Restart smelt into the installed version once idle, and resume; see [upgrades](cli.md#upgrades)              |
| `/exit`, `/quit`                                                       | Exit (also `:q`, `:qa`, `:wq`, `:wqa`); asks again over a running command or a stashed prompt                |

### Context size

`/context` shows a colored grid of the model's context window with a small
legend in prompt order: system prompt, skills, `AGENTS.md` instructions,
plugin guidance, tools, history, and free space. The header shows estimated tokens,
window size, and percentage used. Each square represents an equal share of the
window. Overfull contexts use a full grid and show a percentage above 100%.
If the window size is unknown, the grid shows the composition of used context.

| Legend       | What it contains                                                                              |
| ------------ | --------------------------------------------------------------------------------------------- |
| System       | smelt's built-in agent rules, or your `--system-prompt` override.                             |
| Skills       | Available skill names and short descriptions, not their full guides.                          |
| Instructions | Global `~/.config/smelt/AGENTS.md` and the nearest project `AGENTS.md` and `AGENTS.local.md`. |
| Plugins      | Extra agent instructions added by enabled Lua plugins.                                        |
| Tools        | Names, descriptions, and input schemas for tools the agent can call.                          |
| History      | Messages, tool results, loaded guides, and any compaction summary.                            |
| Free         | Context space left for more input.                                                            |

The command is local: it makes no model request and adds no conversation history.
The `~` marker means an estimate: UTF-8 bytes divided by four, not a provider
tokenizer. Provider framing, attachment tokenization, and hidden instructions
can differ. Native agent backends show a `partial` marker. Cached tokens still
occupy context. Unsent prompt text and in-flight request snapshots are excluded.

### Upgrade status

- `/upgrade` starts or follows a background installation.
- `/upgrade check` checks now without installing, bypassing the hourly cache.
- `/changelog` shows cached or bundled release notes while refreshing stale data
  in the background. It shares the stable release feed with `/upgrade`.
- `/upgrade status` shows live installation progress across sessions.

Closing smelt or the status view does not stop installation. Restart smelt to
use the new version. If installation is interrupted, run `/upgrade` to retry.

For shell commands and options, see [CLI upgrades](cli.md#upgrades).

### Goals

Enable `/goal` with `require("smelt.plugins.goal")` in `init.lua`.

`/goal <objective>` starts a persistent goal that smelt keeps pursuing across
turns. The sub-commands and the auto-continue setting are described under
[Goals and auto-continue](../guide/sessions.md#goals-and-auto-continue).

### Diff viewer

`/diff` opens one floating viewer with three views: **Changes**, **Branch**,
and **History**. The view names sit in the file pane's top border. Click one,
press `Tab` / `Shift-Tab` to cycle, or press `Alt-1`, `Alt-2`, or `Alt-3`. In a
narrow pane, the other views shorten to their initials.

- **Changes** shows staged, unstaged, and untracked files, with staging controls.
- **Branch** lists commits reachable from `HEAD` but not from the comparison
  base (`base..HEAD`). The base defaults to `main`, then `master`. Use `Alt-b`
  to enter a different base, or `/diff --base <base>`. `/diff <base>..<head>`
  reviews another branch or ref instead of `HEAD`, with no checkout; either side
  may be left out, and `...` works the same. The upstream/push target
  is not used. No fetch runs in the background. With no such commits, Branch
  shows **up to date with &lt;base&gt;**.
- **History** lists commits reachable from `HEAD` (`/diff --history`). Select
  **load older commits** and press `Enter` to load another page. Pages stay
  pinned to the loaded HEAD until refresh.

Selecting a commit previews its patch, subject, author, and date. Commit rows
show green additions and red deletions; binary changes have a `binary` marker.
Press `Enter` in the commit list to open its file tree, and `Backspace` to return
to the list. Branch also has **Combined changes**, which compares the
merge base to HEAD (`base...HEAD`). Its totals come from the combined patch,
not the sum of commit statistics. Uncommitted files are excluded.

Press `Alt-r` to open revision entry and enter a commit ID, tag, or revision,
or open it directly with `/diff <revision>`. `Alt-b` opens comparison-base entry.
These bordered input rows appear only while editing; `Enter` submits and `Esc`
cancels without closing the viewer. Commit patches compare against the
first parent, including merge commits. Root commits compare against the empty
tree. Historical comparisons are read-only; staging shortcuts cannot modify
the index there.

`/diff -- <path>...` limits every view to changes under those paths: the
changed files, the commits that touch them, their line totals and their
patches. The header shows the paths. Paths are Git pathspecs relative to the
working directory, so `'*.rs'` works too. Committing still commits everything
staged.

Changes uses two panes: a file tree on the left
and one continuous, syntax-highlighted diff on the right. The tree has two
sections: `unstaged` (including untracked files, marked `?`) and `staged`. A file
with both kinds of changes appears in both. Status letters are colored: green for
added, yellow for modified, red for deleted and conflicted, blue for renamed.

Click a file to jump to it, or a folder to fold it. Drag the divider to resize the
panes. `s`, `u` and `-` stage and unstage the selected file, folder, or section
without touching the working tree. Folders include all descendants, even when
collapsed. `-` stages an unstaged selection or unstages a staged selection.
The viewer loads a snapshot when opened. Changes made outside the viewer do not
update it automatically; press `r` to load the current repository state. Staging
and unstaging in the viewer refresh the snapshot after the operation. Staging uses
the selected files' current contents, not the displayed patch; refresh first if
files may have changed. Folder and section actions use the paths in the snapshot.
`c` commits what is staged and `C` amends the last commit. Git's own editor opens
over the viewer, which shows again once the commit is made. When Git or a hook
rejects it, the page stays open to read why; `Esc` goes back to the viewer.
Refreshes preserve collapsed folders and restore selection and scroll position
when possible.
If a refresh fails, the previous view stays with a `stale - r refresh` marker.

| Key                          | Action                                                                      |
| ---------------------------- | --------------------------------------------------------------------------- |
| `Tab` / `Shift-Tab`          | Next/previous view                                                          |
| `Ctrl-W w`, `Ctrl-W h` / `l` | Switch between files and diff                                               |
| `[` / `]`                    | Previous/next file                                                          |
| `{` / `}`                    | Previous/next hunk                                                          |
| `s` / `u`, `-`               | Stage/unstage the selected file, folder, or section; `-` toggles by section |
| `c` / `C`                    | Commit what is staged, or amend the last commit                             |
| `Enter`                      | Expand/collapse unchanged context, or open a file or folder from the tree   |
| `v` / `V`, `y`               | Visual selection and copy                                                   |
| `r`                          | Refresh                                                                     |
| `q`, `Esc`, `Ctrl-C`         | Close                                                                       |

Vim motions (`j`/`k`, `gg`/`G`, `w`/`b`, counts, `Ctrl-U`/`Ctrl-D`) work in both
panes. `Ctrl-W >`, `<` and `=` resize the panes.

The viewer is the bundled `smelt.plugins.diff` plugin. Disable it by adding
`smelt.builtins.disable({ plugins = { "diff" } })` to `early.lua`.

See also [Resume a session](../guide/sessions.md#resume-a-session),
[Worktrees](../guide/parallel.md#work-in-worktrees),
[Search and copy the conversation](../guide/sessions.md#search-and-copy-the-conversation)
and [Turn notifications](../guide/sessions.md#get-notified-when-a-turn-ends) for
the commands in those areas.
