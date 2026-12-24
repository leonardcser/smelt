---
title: "Built-in tools"
description: "The tools the smelt coding agent can call: file I/O, search, execution, web, interaction and more, each gated by the permission policy."
---

# Tools

What the agent can call. [Permissions](permissions.md) decide whether a call runs, asks
or is denied. You can [add tools or change these](../extend/tools-and-agent.md) in Lua.

| Tools                                                                                               | Needs                                                            |
| --------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------- |
| [Files](#files), [bash](#commands), [web](#web), [skills](#skills)                                  | Nothing: always on                                               |
| [`show_image`](#show_image), [directory and reload](#directory-and-reload), [questions](#questions) | The terminal UI                                                  |
| [`glob` and `grep`](#search)                                                                        | `require("smelt.plugins.glob")`, `require("smelt.plugins.grep")` |
| [`edit_notebook`](#edit_notebook)                                                                   | `require("smelt.plugins.notebook")`                              |
| [Goals](#goals)                                                                                     | `require("smelt.plugins.goal")`                                  |
| [Language servers](../extend/bundled-plugins.md#language-servers)                                   | `require("smelt.plugins.lsp")` and a server                      |
| [`present_plan`](#plans)                                                                            | Plan mode                                                        |

## Files

### `read_file`

Reads a text file, a Jupyter notebook or, if the model accepts them, an image (png,
jpg, gif, webp) or PDF. Lines over 2,000 bytes are shortened and marked.

| Parameter    | Description                                   |
| ------------ | --------------------------------------------- |
| `file_path`  | Absolute path to the file (required)          |
| `offset`     | 1-based line number to start reading from     |
| `limit`      | Number of lines to read (default: 2000)       |
| `timeout_ms` | Timeout in milliseconds (default: 15000)      |

### `show_image`

Shows you an image (png, jpg, gif, webp, bmp) in the transcript, which you can
[view full screen](../guide/prompts.md#view-an-image-full-screen). The model does not see it.
The session keeps files up to 8 MB at full resolution, and larger ones at 2048 pixels.

| Parameter   | Description                           |
| ----------- | ------------------------------------- |
| `file_path` | Absolute path to the image (required) |

### `write_file`

Creates or overwrites a file. It refuses to overwrite one the agent has not read in
this session.

| Parameter   | Description                       |
| ----------- | --------------------------------- |
| `file_path` | Absolute path to write (required) |
| `content`   | Full file content (required)      |

### `edit_file`

Replaces text in one file. If one edit does not match, or overlaps another, nothing is
written.

| Parameter     | Description                                                           |
| ------------- | --------------------------------------------------------------------- |
| `file_path`   | Absolute path to the file (required)                                  |
| `edits`       | List of edits (required), each with the three fields below            |
| `old_string`  | Exact text to replace (required, unique unless `replace_all` is true) |
| `new_string`  | Replacement text (required, must differ from old)                     |
| `replace_all` | Replace every occurrence (default: false)                             |

### `edit_notebook`

Replaces, inserts or deletes one cell of a Jupyter notebook. Opt-in, with
`require("smelt.plugins.notebook")`.

| Parameter       | Description                                                                              |
| --------------- | ---------------------------------------------------------------------------------------- |
| `notebook_path` | Absolute path to the notebook (required)                                                 |
| `cell_number`   | 0-indexed cell number (used when `cell_id` is omitted)                                   |
| `cell_id`       | Cell ID (takes precedence over `cell_number`; for insert, new cell goes after this cell) |
| `new_source`    | New source content (required for replace and insert)                                     |
| `cell_type`     | `code` or `markdown` (required for insert; defaults to current type for replace)         |
| `edit_mode`     | `replace` (default), `insert`, or `delete`                                               |

## Search

Opt-in, with `require("smelt.plugins.glob")` and `require("smelt.plugins.grep")`. Both skip version-control folders and what Git ignores, unless you search inside
one. [File search rules](../customize/settings.md#file-search) can skip more.

### `glob`

Finds files by name, newest first.

| Parameter    | Description                                                 |
| ------------ | ----------------------------------------------------------- |
| `pattern`    | Glob pattern, e.g. `**/*.rs` (required)                     |
| `path`       | Directory to search (default: the working directory)        |
| `timeout_ms` | Timeout in milliseconds (default: 30000)                    |

### `grep`

Searches file contents, with ripgrep if it is installed.

| Parameter        | Description                                                         |
| ---------------- | ------------------------------------------------------------------- |
| `pattern`        | Regular expression to search for (required)                         |
| `path`           | File or directory to search (default: the working directory)        |
| `glob`           | Glob filter for files (e.g. `*.ts`, `*.{ts,tsx}`)                   |
| `type`           | File-type filter (e.g. `js`, `py`, `rust`, `go`)                    |
| `output_mode`    | `files_with_matches` (default), `content`, or `count`               |
| `include_ignored`| Search files and directories ignored by source-control rules        |
| `-i`             | Case-insensitive search                                             |
| `-n`             | Show line numbers (default: true; `content` mode only)              |
| `-A`             | Lines of context after each match (`content` mode only)             |
| `-B`             | Lines of context before each match (`content` mode only)            |
| `-C` / `context` | Lines of context before and after each match (`content` mode only)  |
| `multiline`      | `.` matches newlines and patterns may span lines                    |
| `head_limit`     | Limit output to first N lines (default 250, 0 = unlimited)          |
| `offset`         | Skip first N lines before applying `head_limit`                     |
| `timeout_ms`     | Timeout in milliseconds (default: 30000)                            |

## Commands

### `bash`

Runs a shell command in the [sandbox](permissions.md#the-sandbox) and returns its
output. Each call starts in the working directory, so a `cd` does not last.

| Parameter               | Description                                                                  |
| ----------------------- | ---------------------------------------------------------------------------- |
| `command`               | Shell command to execute (required)                                          |
| `description`           | What the command does, in up to 10 words                                     |
| `timeout_ms`            | Foreground timeout in milliseconds (default: 120000, max: 600000)            |
| `run_mode`              | `foreground` (default), `background`, or `background_no_followup`            |
| `background_on_timeout` | Keep a command that times out running in the background (default: true)      |
| `access`                | Sandbox level: `read`, `write` or `full` (default: the current mode's level) |

- Editors, pagers and other interactive commands are blocked. So is a trailing `&`: use
  `run_mode` instead.
- In the background, a command returns a job ID such as `proc_k3f9x2`, and its result
  comes back when it ends. Use `background_no_followup` for servers and watchers: they
  never call the agent back. When smelt restarts itself, it runs them again under the same IDs.
- Up to 64 commands run at once.
- Of a result over 8 KiB, the agent sees the beginning, the end and a file with the
  rest, up to 2,000 lines or 100,000 bytes. The file goes away after 64 newer results.

`/ps` shows you the [background commands](../guide/parallel.md#run-commands-in-the-background).

### `stop_process`

Stops a background command and returns its output.

| Parameter | Description                           |
| --------- | ------------------------------------- |
| `id`      | Job ID, e.g. `proc_k3f9x2` (required) |

## Directory and reload

### `switch_cwd`

Moves the whole session to another directory, with its instructions, skills and
sandbox. In Write mode, going back to where the session started does not ask.

| Parameter | Description                                                                                |
| --------- | ------------------------------------------------------------------------------------------ |
| `path`    | Directory to enter, absolute, relative to the current cwd, or starting with `~` (required) |

### `enter_worktree`

Creates or opens a [managed worktree](../guide/parallel.md#work-in-worktrees) and moves
the session there.

| Parameter | Description                       |
| --------- | --------------------------------- |
| `name`    | Name of the worktree (required)   |
| `base`    | Git ref to start from             |

### `smelt_reload`

[Reloads](../customize/index.md#reloading) the config, `AGENTS.md` and skills when the
turn ends.

| Parameter | Description                                                                 |
| --------- | --------------------------------------------------------------------------- |
| `now`     | Reload before the agent's next step, so it can use the change in this turn  |

## Web

Results are cached for 15 minutes. [`web_fetch_render`](../customize/settings.md#web_fetch_render) sets how pages
are rendered, and [`web_search_provider`](../customize/settings.md#web_search_provider) which search is used.

### `web_fetch`

Fetches a page and has a [helper model](../customize/providers.md#helper-models) take
out what `prompt` asks for.

| Parameter | Description                                                      |
| --------- | ---------------------------------------------------------------- |
| `url`     | URL to fetch, must start with `http://` or `https://` (required) |
| `prompt`  | What to extract or answer from the page content (required)       |
| `format`  | `markdown` (default), `text`, or `html`                          |
| `timeout` | Timeout in seconds (default: 30, max: 120)                       |

- It reads up to 5 MB and returns up to 2,000 lines or 50 KB.
- It does not follow redirects to another domain, except to add or drop `www.`.
- For pages that need JavaScript, set
  [`web_fetch_renderer_command`](../customize/settings.md#web_fetch_renderer_command) to a program that
  reads `{url, timeout_ms, max_response_bytes}` as JSON on stdin and writes
  `{status, final_url, html, truncated}` to stdout.

### `web_search`

Searches with Brave if `BRAVE_SEARCH_API_KEY` is set, or else with DuckDuckGo. Returns
titles, addresses and descriptions.

| Parameter | Description             |
| --------- | ----------------------- |
| `query`   | Search query (required) |

## Questions

### `ask_user_question`

Asks you one to four questions, each with two to four options and room for your own
answer. The agent waits for your reply.

| Parameter   | Description                                                                                                                                                         |
| ----------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `questions` | List of 1-4 question objects (required). Each has `question`, `header` (short label, max 12 chars), `options` (2-4 `{label, description}` items), and `multiSelect` |

The dialog takes one answer per question, even with `multiSelect`.

## Skills

### `load_skill`

Loads the instructions of a [skill](../customize/agent.md#skills).

| Parameter | Description                          |
| --------- | ------------------------------------ |
| `name`    | Name of the skill to load (required) |

## Goals

For [goals](../guide/sessions.md#goals-and-auto-continue) that last over several turns. Opt-in,
with `require("smelt.plugins.goal")`. The agent only creates or clears a goal when you ask.

### `get_goal`

Returns the goal, its state and its progress. It takes no parameters.

### `create_goal`

Starts a goal. It fails while another one is unfinished.

| Parameter       | Description                                       |
| --------------- | ------------------------------------------------- |
| `objective`     | Objective to pursue (required)                    |
| `summary`       | Short label for the goal bar                      |
| `auto_continue` | Continue automatically while idle (default: true) |

### `update_goal`

Updates the progress shown in the goal bar.

| Parameter  | Description                                  |
| ---------- | -------------------------------------------- |
| `progress` | Short label for the current phase (required) |

### `set_goal_state`

Finishes, blocks or resumes the goal.

| Parameter | Description                                                            |
| --------- | ---------------------------------------------------------------------- |
| `state`   | `done`, `blocked` or `active` (required)                               |
| `reason`  | Proof that it is done, or why it is or is no longer blocked (required) |

`done` and `blocked` stop auto-continue. Only you can lift a pause of your own, with
`/goal resume`.

### `clear_goal`

Removes the goal without completing it. It takes no parameters.

## Plans

### `present_plan`

In Plan mode, shows you a plan to save as a draft, approve (and switch to Read), or
approve and apply (and switch to Write).

| Parameter   | Description                                                                  |
| ----------- | ---------------------------------------------------------------------------- |
| `title`     | Title (required for a new plan)                                              |
| `slug`      | File name in kebab-case (required for a new plan)                            |
| `plan`      | The plan in Markdown (required for a new plan)                               |
| `plan_path` | Path of a saved `plan.md`, to show it again after changes                    |
