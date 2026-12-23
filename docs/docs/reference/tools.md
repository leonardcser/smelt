---
title: "Built-in tools"
description: "The tools the smelt coding agent can call: file I/O, search, execution, web, interaction and more, each gated by the permission policy."
---

# Tools

Built-in tools the agent can call. Each call has an access level that the
[permission policy](permissions.md) checks before it runs. Tools are implemented in
Lua and are pluggable; see the [plugins guide](../extend/tools-and-agent.md) for how to
add or override tools.

## File I/O

These tools let the agent inspect and mutate source code. File I/O is the most
common operation in a coding workflow, so read tools are auto-approved by
default; writes and edits prompt for confirmation.

### `read_file`

Reads a file from the local filesystem. Supports text, provider-compatible
images (png, jpg/jpeg, gif, webp), SVG as text, and PDFs when the active
model/provider accepts that media. Jupyter notebooks (`.ipynb`) are rendered as
numbered cells with their type, source, and outputs. Use `offset` and `limit` to
read a window of a large text file. The model receives source text without line
numbers. The transcript shows numbered lines. Both flag lines shortened at the
2,000-byte limit and show how many bytes were returned.

| Parameter    | Description                                   |
| ------------ | --------------------------------------------- |
| `file_path`  | Absolute path to the file (required)          |
| `offset`     | 1-based line number to start reading from     |
| `limit`      | Number of lines to read (default: 2000)       |
| `timeout_ms` | Read timeout in milliseconds (default: 15000) |

### `show_image`

Shows you an image file (png, jpg, gif, webp, bmp) in the transcript, with
Kitty graphics or colored half-blocks. The model does not see it; it uses
`read_file` for that. Interactive sessions only. To remove it, add
`smelt.builtins.disable({ tools = { "show_image" } })` to `early.lua`.

| Parameter   | Description                           |
| ----------- | ------------------------------------- |
| `file_path` | Absolute path to the image (required) |

#### Full-screen image viewer

In the transcript, press **Enter** on a `show_image` block, or on the label of an
image in one of your messages. `Ctrl+click`, or `gf` in vim normal mode, opens
the same images and also those in the prompt, where **Enter** sends. To use
another key, bind the `view_image` action of the `prompt` or `transcript` scope.

| Control                     | Action                                                         |
| --------------------------- | -------------------------------------------------------------- |
| `Ctrl` + wheel              | Zoom around the pointer if your terminal forwards the modifier |
| `+` / `-`                   | Zoom around the center                                         |
| Double-click                | Zoom to 2x at the pointer or return to fit                     |
| Scroll, drag, or arrow keys | Pan                                                            |
| `f`                         | Fit the image to the screen                                    |
| `Esc` or `q`                | Close the image                                                |

### `write_file`

Writes a file to the local filesystem, overwriting any existing file at the
path. Refuses to overwrite a file that has not been read in this session, and
refuses Jupyter notebooks (use `edit_notebook`). The confirm dialog shows a
syntax-highlighted preview of the new content.

| Parameter   | Description                       |
| ----------- | --------------------------------- |
| `file_path` | Absolute path to write (required) |
| `content`   | Full file content (required)      |

### `edit_file`

Applies a non-empty array of `edits` to one `file_path`. All replacements match
the original file. If any match fails or overlaps another, nothing is written.
The confirm dialog shows a scrollable inline diff. For Jupyter notebooks, use
`edit_notebook`.

Each edit accepts:

| Parameter     | Description                                                           |
| ------------- | --------------------------------------------------------------------- |
| `old_string`  | Exact text to replace (required, unique unless `replace_all` is true) |
| `new_string`  | Replacement text (required, must differ from old)                     |
| `replace_all` | Replace every occurrence (default: false)                             |

### `edit_notebook`

Opt-in: add `require("smelt.plugins.notebook")` to `~/.config/smelt/init.lua`.
This registers the editing tool and its previews. Reading notebooks through
`read_file` remains available by default.

Edits a Jupyter notebook (`.ipynb`) cell. Supports replacing, inserting, and
deleting cells. Identify cells by `cell_id` or `cell_number` (0-indexed).
Inserts show the new cell content in the confirm dialog; replace and delete show
a scrollable diff.

| Parameter       | Description                                                                              |
| --------------- | ---------------------------------------------------------------------------------------- |
| `notebook_path` | Absolute path to the notebook (required)                                                 |
| `cell_number`   | 0-indexed cell number (used when `cell_id` is omitted)                                   |
| `cell_id`       | Cell ID (takes precedence over `cell_number`; for insert, new cell goes after this cell) |
| `new_source`    | New source content (required for replace and insert)                                     |
| `cell_type`     | `code` or `markdown` (required for insert; defaults to current type for replace)         |
| `edit_mode`     | `replace` (default), `insert`, or `delete`                                               |

## Search

Search tools let the agent discover files and grep for patterns without needing
a shell escape. Results are sorted and filtered so the model gets only what it
asked for.

Enable either tool independently in `init.lua`:

```lua
require("smelt.plugins.glob")
require("smelt.plugins.grep")
```

Both skip version-control folders and what Git ignores, unless you search inside
one. [File search rules](../customize/settings.md#file-search) can skip more.

### `glob`

Fast file pattern matching. Supports `**` recursive globs. Results are sorted by
modification time, newest first.

| Parameter    | Description                                                 |
| ------------ | ----------------------------------------------------------- |
| `pattern`    | Glob pattern, e.g. `**/*.rs` (required)                     |
| `path`       | Directory to search (defaults to current working directory) |
| `timeout_ms` | Timeout in milliseconds (default: 30000)                    |

### `grep`

Regex search over file contents. Uses ripgrep when available and falls back to
`grep`. Supports file-type and glob filters, multiline mode, and three output
modes.

| Parameter        | Description                                                         |
| ---------------- | ------------------------------------------------------------------- |
| `pattern`        | Regular expression to search for (required)                         |
| `path`           | File or directory to search (defaults to current working directory) |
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

## Execution

Run shell commands and background processes. Bash is the agent's escape hatch
into your build system, package manager, and test runner. Output is captured and
returned so the model can react to failures.

### `bash`

Executes a non-interactive bash command and returns its output. Each call starts
in the session's working directory; `cd` inside one command does not persist to
the next call.

| Parameter               | Description                                                                  |
| ----------------------- | ---------------------------------------------------------------------------- |
| `command`               | Shell command to execute (required)                                          |
| `description`           | Short (max 10 words) description of what this command does                   |
| `timeout_ms`            | Foreground timeout in milliseconds (default: 120000, max: 600000)            |
| `run_mode`              | `foreground` (default), `background`, or `background_no_followup`            |
| `background_on_timeout` | Move a foreground command to the background if it times out (default: true)  |
| `access`                | Sandbox level: `read`, `write` or `full` (default: the current mode's level) |

**Behavior:**

- Commands run in the OS [sandbox](permissions.md#the-sandbox) at `access`, and
  child processes inherit it. Asking for more than the mode allows goes through
  the permission policy
- Interactive commands (editors, pagers, interactive rebases) are blocked
- Shell backgrounding (`&`) in the command string is rejected
- Stdout and stderr are multiplexed as bounded line output
- A non-zero exit code is flagged as an error, and the result ends with how
  the command ended, such as `process exited with code 1`
- The call can be cancelled from the UI while it is still foreground
- Each job runs in its own systemd scope on supported Linux systems, with a
  process-group fallback on Unix and a Job Object on Windows
- `foreground` waits for the command's result. With `background_on_timeout=true`
  (default), a command that reaches `timeout_ms` keeps running as the same
  supervised background job and its result is delivered on exit
- `background` returns a job ID such as `proc_123` without waiting for exit.
  smelt delivers the result to the agent on exit and starts a follow-up turn if
  needed. Use this for long builds or tests
- `background_no_followup` also returns a job ID, but the job does not make
  the session wait or deliver a result to the agent on exit. Use this for
  servers or watchers. You can still inspect their output with `read_file`.
  When smelt restarts itself, it runs these jobs again under the same IDs
- Linux cgroup OOM termination is reported separately from an ordinary signal
- At most 64 shell jobs run concurrently; excess spawns fail instead of allowing
  unbounded process and output growth
- Completed output remains available in a bounded recent-job cache; older
  snapshots are evicted by count or aggregate memory usage

For results over 8 KiB, `bash` and `stop_process` return the beginning and end
plus a temporary path for `read_file`. Background completion notices use the
same preview. The file holds the captured output, subject to the existing
2,000-line and 100,000-byte capture limits. Foreground and stopped results
expire after 64 newer saved results or when the session clears its jobs.

Background jobs, including foreground commands that time out, return a temporary
output path. Use `read_file` on that path to inspect stdout and stderr. The file
includes the exit status on completion and expires with the cached job. If
`stop_process` stops a running job, its original path stays readable under the
same retention limit as saved foreground results.
Use `stop_process` with the returned job ID. `/ps`
shows the same supervised jobs with bounded output, PID, and duration. Avoid
broad filename-based cleanup with `pkill -f` or `killall`: it can stop smelt or
unrelated processes. For processes outside these managed jobs, identify and
verify the exact target PID before stopping it.

### `stop_process`

Stops a running background bash process and returns its buffered output.

| Parameter | Description                                                |
| --------- | ---------------------------------------------------------- |
| `id`      | Opaque background job ID, e.g. `proc_123` (required)       |

## Workspace and runtime

These tools change smelt itself, not only a subprocess. They are
interactive-only and omitted in headless mode.

### `switch_cwd`

Switches smelt's real process working directory. Future relative tool calls,
project instructions, skills, session metadata, and the workspace the sandbox may
write use the new checkout. This differs from `cd` inside `bash`, which affects only
that one shell process.

In `write` mode, the agent can return to the session's starting checkout without
asking unless you detach it or path rules restrict it.

| Parameter | Description                                                                                |
| --------- | ------------------------------------------------------------------------------------------ |
| `path`    | Directory to enter, absolute, relative to the current cwd, or starting with `~` (required) |

### `enter_worktree`

Creates or opens a smelt-managed git worktree and then performs the equivalent
of `switch_cwd`. Names are normalized, capped at 64 characters, and deduplicated.
The default base is `main`, then `master`, then `HEAD`; the configured
`smelt.settings.worktree_root` controls where worktrees are stored.

| Parameter | Description                       |
| --------- | --------------------------------- |
| `name`    | Semantic worktree name (required) |
| `base`    | Optional git base ref             |

Managed worktree agents do not push, open pull requests, merge, or remove the
worktree unless you explicitly ask. See
[Managed worktrees](../guide/parallel.md#work-in-worktrees).

### `smelt_reload`

Reloads smelt's config when the current turn ends, the same as `/reload`: the
bundled runtime, your Lua config and a trusted project's, `AGENTS.md` and
skills. It takes no parameters. Several calls in one turn make one reload. See
[Reloading](../customize/index.md#reloading).

## Web

Fetch live documentation, API specs, or reference material from the internet.
Results are cached for 15 minutes so repeated queries don't hammer the same
endpoint.

### `web_fetch`

Fetches a URL, converts the page to markdown, and asks an isolated LLM call to
extract only what the `prompt` asks for. In the default `auto` rendering mode,
challenge responses and sparse SPA shells are retried through an optional renderer
executable. Responses are cached for 15 minutes per URL, format, and rendering mode.

| Parameter | Description                                                      |
| --------- | ---------------------------------------------------------------- |
| `url`     | URL to fetch, must start with `http://` or `https://` (required) |
| `prompt`  | What to extract or answer from the page content (required)       |
| `format`  | `markdown` (default), `text`, or `html`                          |
| `timeout` | Timeout in seconds (default: 30, max: 120)                       |

**Limits:**

- Direct HTTP response bodies are capped at 5 MB while streaming
- Transient direct HTTP failures are retried within the requested total timeout
- Final output is capped at 2,000 lines or 50 KB (truncation noted)
- Cross-domain redirects are refused; redirects that only add or remove `www.` are accepted
- Browser rendering requires `web_fetch_renderer_command`. The executable receives `{url, timeout_ms, max_response_bytes}` JSON on stdin and must return `{status, final_url, html, truncated}` JSON on stdout
- Direct HTTP and renderer fallback share one total timeout, and renderer redirects receive the same cross-domain validation

### `web_search`

Searches the web using DuckDuckGo or the official Brave Search API. Returns a
numbered list of results with title, URL, and description. Results are cached for
15 minutes per query. The default `auto` provider uses Brave when the environment
variable named by `brave_search_api_key_env` is set, otherwise it uses keyless
DuckDuckGo. If Brave fails transiently in `auto` mode, DuckDuckGo is attempted as
a fallback.

| Parameter | Description             |
| --------- | ----------------------- |
| `query`   | Search query (required) |

## Interaction

Ask the user structured questions when the agent needs a decision it can't make
on its own, for example, choosing between two implementation approaches or
confirming an ambiguous requirement.

### `ask_user_question`

Asks you 1-4 questions with 2-4 selectable options each. A free-text "Other"
input is offered alongside the options for each question. Available in
interactive mode only; the agent's turn is blocked until you reply.

| Parameter   | Description                                                                                                                                                         |
| ----------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `questions` | List of 1-4 question objects (required). Each has `question`, `header` (short label, max 12 chars), `options` (2-4 `{label, description}` items), and `multiSelect` |

`multiSelect` is accepted by the schema, but the current dialog records one
option or the free-text Other value per question.

## Knowledge

Load domain-specific instructions on demand. Skills keep the system prompt lean
by injecting only the knowledge relevant to the current task.

### `load_skill`

Loads a skill by name to give the agent specialized instructions and knowledge
for a task. The tool is available when the skill index contains at least one
skill, including bundled skills. See [Skills](../customize/agent.md#skills)
for how to create and organize skills.

| Parameter | Description                          |
| --------- | ------------------------------------ |
| `name`    | Name of the skill to load (required) |

## Goal coordination

The opt-in goal plugin adds tools for persistent, user-requested objectives.
Enable it with `require("smelt.plugins.goal")` in `~/.config/smelt/init.lua`.
Goals survive across turns in the current session and can drive idle
auto-continue. The agent must not create one merely because a task is long.

### `get_goal`

Returns the current goal's objective, lifecycle state, progress, auto-continue
setting, id, and timestamps. It takes no parameters.

### `create_goal`

Creates a goal when you explicitly ask to start or set one. It fails while an
unfinished goal exists.

| Parameter       | Description                                       |
| --------------- | ------------------------------------------------- |
| `objective`     | Objective to pursue (required)                    |
| `summary`       | Optional short label for the goal bar             |
| `auto_continue` | Continue automatically while idle (default: true) |

### `update_goal`

Takes only `progress` (required), a short label for a meaningful phase or
milestone. Updating progress never changes the goal state or auto-continue.

### `set_goal_state`

Requires both `state` and `reason`. Use `update_goal` for progress instead.

| `state`   | Required `reason`                                                            |
| --------- | ---------------------------------------------------------------------------- |
| `done`    | Current evidence that the full objective is complete.                        |
| `blocked` | Why no meaningful work can proceed without user input or an external change. |
| `active`  | Why an agent-created block no longer applies.                                |

`done` and `blocked` stop auto-continue. `active` restores the previous setting.
Only the user can lift a manual pause or a block of unknown origin with `/goal resume`.

### `clear_goal`

Removes the current session goal only when you explicitly ask to clear, cancel,
stop, or remove it. It takes no parameters and is safe to call when no goal is
set. Clearing hides the goal bar and stops future goal-driven auto-continuation
without marking the objective complete or interrupting the current turn.

## Mode-specific

Tools that only appear in certain modes.

### `present_plan`

Plan mode only. Built in and autoloaded by default. Called by the agent to
present a written plan after discussion. The review dialog renders the proposed
plan as markdown and lets you choose `save draft`, `approve` (switch to Read),
or `approve and apply` (switch to Write). The transcript only shows the plan
body after one of those options is accepted, using the same line-numbered file
view as `write_file`. Existing drafts should be revised with file tools against
the full saved `plan.md` path, then presented again with `plan_path`.

| Parameter   | Description                                                                  |
| ----------- | ---------------------------------------------------------------------------- |
| `title`     | Human-readable plan title; required for a new artifact                       |
| `slug`      | Kebab-case filename slug; required for a new artifact                        |
| `plan`      | Markdown plan body; required for a new artifact                              |
| `plan_path` | Full path to an existing saved `plan.md` to present after editing/refinement |

## Optional plugins

The bundled `smelt.plugins.lsp` plugin adds language-server tools for code
navigation (outline, definitions, references, diagnostics, rename). Enable it
from `init.lua`; see [Bundled plugins](../extend/bundled-plugins.md).
