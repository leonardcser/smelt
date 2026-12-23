---
title: "CLI reference"
description: "The smelt command line: flags for the initial message, connection, behavior, sampling, sessions and runtime, plus subcommands and exit status."
---

# CLI

```
smelt [OPTIONS] [MESSAGE]
smelt auth
smelt config default
smelt config check
smelt export history [--output <PATH>] <SESSION>
smelt export requests [--output <PATH>] <SESSION>
smelt session doctor [<SESSION>] [--json]
smelt session backup <OUTPUT>
smelt status (--pid <PID> | --all) [--json]
smelt status --pid <PID> --file
smelt status --dir
smelt upgrade [--background] [--channel stable|unstable] [--json]
smelt upgrade check [--channel stable|unstable] [--json]
smelt upgrade status [--json]
```

smelt sends `MESSAGE` on startup. If you have no config file, running `smelt`
without arguments opens the setup wizard.

CLI flags override config. smelt remembers choices like `/model` for the next
launch unless you disable `smelt.settings.remember`.

Use `--headless` for one prompt or `--headless --control` to keep a session
running. See [Live sessions](#live-sessions).

## Initial message

Use either a positional message or `--prompt-file <PATH>`, not both:

```bash
smelt --prompt-file prompt.txt
```

The file must be UTF-8 and is read once, as is. Relative paths resolve from the
directory you launched in. Stdin is not read; `-` is a literal filename. File input
avoids argument size limits, but the path is still visible in the process list, so
use a neutral filename.

## Subcommands

| Subcommand              | Description                                                                             |
| ----------------------- | --------------------------------------------------------------------------------------- |
| `smelt auth`            | Provider picker for login/logout flows and API-key provider snippets                    |
| `smelt config default`  | Print a default `init.lua` template with built-in setting values and commented examples |
| `smelt config check`    | Load your config without starting a session; exit 1 with the error if it fails          |
| `smelt diff [VIEW]`     | Review, stage, commit and push Git changes without an agent session                     |
| `smelt edit PATH`       | Edit a file without an agent session, optionally at `PATH:LINE:COLUMN`                  |
| `smelt export history`  | Export semantic history rows for a saved session as JSONL                               |
| `smelt export requests` | Export request audit entries for a saved session as JSONL                               |
| `smelt files [QUERY]`   | Find files by name and open them in your editor                                         |
| `smelt search [QUERY]`  | Search file contents and open matches in your editor                                    |
| `smelt session doctor`  | Check session database integrity and storage sizes without changing data                |
| `smelt session backup`  | Copy every saved session into a new consistent database file                            |
| `smelt status`          | Read the public status of one or all running smelt processes                            |
| `smelt upgrade`         | Check for and install the newest smelt build                                            |
| `smelt upgrade check`   | Check for updates without installing                                                    |
| `smelt upgrade status`  | Show installation progress or the last result                                           |

`smelt diff`, `smelt edit`, `smelt files` and `smelt search` open the same tools as
[`/diff`, `/edit`, `/files` and `/search`](commands.md), filling the terminal. They start
no agent session, and smelt quits when you close the tool. Each one also takes
`-C <PATH>`.

`smelt diff` and `/diff` options:

| Flag            | Description                                                                        |
| --------------- | ---------------------------------------------------------------------------------- |
| `[REVISION]`    | A revision to show in the history, or `BASE..HEAD` to review `HEAD` against `BASE` |
| `-b, --branch`  | Review the branch against its base, by default `main` or `master`                  |
| `--base <BASE>` | Review the branch against `BASE`                                                   |
| `--history`     | Open the commit history                                                            |
| `-- <PATH>...`  | Show only changes to these paths, in every view                                    |

`smelt diff main..feature` reviews the `feature` branch against `main` without
a checkout. Either side of a range may be left out, and `...` works the same.
`smelt diff -- crates/tui` shows only the changes under `crates/tui`.

`smelt files` and `smelt search` options:

| Flag          | Description                                                      |
| ------------- | ---------------------------------------------------------------- |
| `[QUERY]`     | Query to start with. Put a query that starts with `-` after `--` |
| `-g, --git`   | Look in Git-tracked files only                                   |
| `-e, --regex` | `smelt search` only. Read the query as a regular expression      |

`smelt export history` and `smelt export requests` options:

| Flag                  | Description                           |
| --------------------- | ------------------------------------- |
| `<SESSION>`           | Session id or unique prefix to export |
| `-o, --output <PATH>` | Output file path. Defaults to stdout  |

### Live sessions

Enable control with `smelt --control` or `/control on` in a running terminal.
Use `smelt session list` to find `<SESSION>`.

```text
smelt --control [MESSAGE]
smelt --headless --control [MESSAGE]

smelt session list [--json]
smelt session watch [SESSION [--events]]
smelt session get <SESSION> [RESOURCE] [--json]
smelt session get <SESSION> messages [--last N] [--before CURSOR] [--json]
smelt session get <SESSION> usage [--refresh PROVIDER] [--json]
smelt session get <SESSION> submissions [ID] [--json]
smelt session get <SESSION> turns [--after TURN] [--limit N] [--json]
smelt session get <SESSION> turns <TURN> [--json]
smelt session last <SESSION> [--json]

smelt session send <SESSION> <TEXT> [--wait | --key KEY] [--json]
smelt session wait <SESSION> <SUBMISSION> [--json]
smelt session withdraw <SESSION> <SUBMISSION> [--json]
smelt session ask <SESSION> <TEXT> [--json]
smelt session steer <SESSION> <TEXT> [--turn ID] [--json]
smelt session cancel <SESSION> [--turn ID] [--json]
smelt session restart <SESSION> [--json]
smelt session stop <SESSION> [--json]

smelt session run [--json] <SESSION> <COMMAND> [ARG...]
smelt session approve <SESSION> <REQUEST> [--json]
smelt session deny <SESSION> <REQUEST> [--json]
smelt control (--stdio | --public-key)
```

Resources: `models`, `providers`, `modes`, `usage`, `permissions`, `commands`,
`requests`, `submissions`, `turns` and `messages`. Without a resource `get` returns the
live snapshot. `watch` always emits JSON Lines.

See [Local session control](../guide/control.md) for examples, permissions
and JSON-RPC.

### Session maintenance

All saved sessions share one SQLite database. smelt returns freed pages to the
filesystem as it deletes data, so no manual compaction step exists.

| Command                     | Behavior                                                                                       |
| --------------------------- | ---------------------------------------------------------------------------------------------- |
| `session doctor`            | Read-only schema and SQLite integrity check of the session database                            |
| `session doctor <SESSION>`  | Also report the row counts and stored bytes of one session (id or unique prefix)               |
| `session doctor ... --json` | Emit one JSON object suitable for automation                                                   |
| `session backup <OUTPUT>`   | Copy every saved session into a new database file with mode `0600`; never overwrite `<OUTPUT>` |

Both commands are safe while smelt runs. `doctor` exits non-zero when the
integrity check finds issues, so `smelt session doctor --json` works as a health
check.

After a crash, turns that were in flight are marked `interrupted` on the next
writable start. smelt never resends them automatically, because the provider may
already have accepted and billed the request. Review the transcript and retry if
you want to.

### Workflow completion

Run `smelt session complete` from a bash tool, smelt's or Claude Code's, once a
workflow's validation and cleanup succeed. The session becomes `completed` when
the current work ends successfully with nothing queued or awaiting an answer;
otherwise smelt warns. Background processes do not block it. The command works
from any cwd and does not validate the work itself.

Any new work clears `completed`: a turn, a background process waking the agent,
a rewind, a session switch, or a restart. The command requires Unix and a shell
started by an active session. A smelt shell completes only its own turn. A
Claude Code shell completes whatever Claude Code is working on, including a
wake between turns.

### Public runtime status

`smelt status` exposes a small, credential-free status record for shell prompts,
window managers, notifications, and other local automation.

| Flag          | Description                                                 |
| ------------- | ----------------------------------------------------------- |
| `--pid <PID>` | Read one running process                                    |
| `--all`       | List every live process, sorted by PID                      |
| `--json`      | Emit the complete record or array as JSON                   |
| `--file`      | With `--pid`, print the status file path without reading it |
| `--dir`       | Print the status directory and do not read any status       |

Use either `--pid`, `--all`, or `--dir`. `--file` requires `--pid`; incompatible
combinations are rejected. Human-readable `--pid` output prints every field as
`key: value`, nested fields as `session.slug`, while `--all` prints a compact
table. Prefer `--json` for automation.

JSON records contain:

| Field                             | Values or meaning                                                                              |
| --------------------------------- | ---------------------------------------------------------------------------------------------- |
| `schema`, `app`, `version`, `pid` | Schema version, application name and version, and process id                                   |
| `state`                           | `idle`, `busy`, `waiting`, `completed`, or `needs_attention`                                   |
| `reason`                          | Optional `permission`, `question`, `turn_complete`, `error`, `auth`, `setup`, or `interrupted` |
| `state_since_ms`                  | Unix timestamp of when the process entered `state`                                             |
| `focused`                         | Whether the terminal showing the process has focus                                             |
| `running_procs`, `running_agents` | Background processes and subagents the session runs                                            |
| `workspace`                       | Where the process works (see below)                                                            |
| `session`                         | The session the process shows (see below)                                                      |
| `control`                         | Optional [live control target and activity](../guide/control.md#persistent-json-rpc)           |
| `updated_at_ms`                   | Unix timestamp of the latest status change                                                     |

The `workspace` object contains:

| Field      | Values or meaning                                                   |
| ---------- | ------------------------------------------------------------------- |
| `cwd`      | Working directory of the process                                    |
| `root`     | The Git checkout that contains `cwd`, or `cwd` outside a repository |
| `project`  | Project name: the main checkout's directory name                    |
| `branch`   | Optional current Git branch                                         |
| `worktree` | Optional name of the worktree smelt manages at `root`               |

The `session` object contains:

| Field           | Values or meaning                                   |
| --------------- | --------------------------------------------------- |
| `id`            | Session id, as `smelt --resume` takes it            |
| `title`, `slug` | Optional generated title and its short slug         |
| `parent_id`     | Optional id of the session this one was forked from |
| `mode`, `model` | Optional agent mode and model key                   |
| `created_at_ms` | Unix timestamp of the session's creation            |

Scheduled continuations remain `busy`. Pending background work or result delivery
reports `waiting`, unless the session is `completed`. Permissions, questions, and
turn errors report `needs_attention`.

For servers or watchers, use `run_mode="background_no_followup"` on `bash`
so the job does not put the session in `waiting` or trigger a turn on exit.

Status is written only when it changes, so an idle process stays asleep. Each
process holds a lock on `<pid>.lock` while it runs; records of exited processes
are ignored and removed. Files live under `$XDG_RUNTIME_DIR/smelt/status` (the
temporary directory if unset), readable only by you on Unix.

### Upgrades

smelt checks for a new release at startup and every hour, and installs it in
the background. Running sessions then restart into it once nothing runs and you
have left the terminal, and resume where they were. They also follow other
installs that replace the executable, such as `cargo install`, but never move to
an older version by themselves.

| Command           | Effect                                                                    |
| ----------------- | ------------------------------------------------------------------------- |
| `/restart`        | Restart this session, once it is idle                                     |
| `/restart now`    | Restart this session now and stop its turn, commands, programs and agents |
| `/restart all`    | Restart every open session, each once it is idle                          |
| `/restart cancel` | Stop waiting to restart, and stay on the running version                  |
| `/upgrade status` | Show the installed version and what this session still waits for          |

A restart waits for commands and agents that report back, and for programs that
run in a window. It does not wait for
servers and other `background_no_followup` commands: it stops them and runs them
again with the same command, directory and sandbox. It also keeps the unsent
prompt and the stash.

A restart keeps the flags the session started with, except those that only
start it: the message, `--prompt-file`, `-C`, `--worktree` and `--resume`.
`--model`, `--mode` and `--reasoning-effort` keep their current values, so a
change made since launch survives.

Set `smelt.settings.autoupgrade = "install"` to keep running sessions on their
version until you restart them, `"notify"` to install only with `/upgrade`, or
`"off"` to stop checking.

Automatic installs need write access to the directory that holds `smelt`.
`~/.local/bin` from the install script works. For `/usr/local/bin`, run
`sudo smelt upgrade`. Source builds only notify.

`smelt upgrade` installs in the foreground; add `--background` to return
immediately. If an upgrade is already running, the command reports its status
instead of starting another.

| Flag                 | Description                        |
| -------------------- | ---------------------------------- |
| `--background`       | Run installation in the background |
| `--channel stable`   | Download the latest stable release |
| `--channel unstable` | Build from `main`                  |
| `--json`             | Print one JSON result              |

Without `--channel`, the command uses the `autoupgrade_channel` setting from
your user config (`init.lua` and global plugins; project config is ignored). If
that config fails to load, the command stops and asks for `--channel`.

`smelt upgrade check` accepts `--channel` and `--json`. It checks now, bypassing
the shared hourly cache, and never installs. Stable checks use the same release
feed as `/changelog`, falling back to GitHub's latest release redirect. Unstable
checks need Git to verify that `main` contains the running commit.
`smelt upgrade status [--json]` reads shared installation status without
contacting GitHub.

Installation requires write access to the directory that holds `smelt`.
Candidates are validated before replacing the installed binary; stable downloads
also verify the release's `SHA256SUMS`. Restart smelt to use the new version.

## Connection

| Flag                  | Description                                                                                                                                              |
| --------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `-m, --model <MODEL>` | Model to use. With configured providers, prefer `provider_name/model_name`; with `--api-base`, use the provider-native model name                        |
| `--api-base <URL>`    | API base URL (overrides config)                                                                                                                          |
| `--api-key-env <VAR>` | Env var holding the API key                                                                                                                              |
| `--type <TYPE>`       | Provider type: `openai-compatible`, `openai`, `codex`, `anthropic-compatible`, `anthropic`, `copilot`, `kimi-code` (auto-detected from URL when omitted) |

With `--api-base`, the type is detected from the URL host (providers registered
in Lua default to `openai-compatible` unless they set `type`):

| API host              | Detected type       |
| --------------------- | ------------------- |
| `api.kimi.com/coding` | `kimi-code`         |
| `api.anthropic.com`   | `anthropic`         |
| `api.openai.com`      | `openai`            |
| `chatgpt.com`         | `codex`             |
| `githubcopilot.com`   | `copilot`           |
| anything else         | `openai-compatible` |

## Behavior

| Flag                         | Description                                                                                                                     |
| ---------------------------- | ------------------------------------------------------------------------------------------------------------------------------- |
| `--prompt-file <PATH>`       | Read the initial message from a UTF-8 file; conflicts with the positional message                                               |
| `--mode <MODE>`              | Starting mode: `read`, `plan`, `write`, `yolo`                                                                                  |
| `--mode-cycle <MODES>`       | Modes for `Shift+Tab` cycling (comma-separated)                                                                                 |
| `--reasoning-effort <LEVEL>` | Starting reasoning. Known labels: `off`, `low`, `medium`, `high`, `xhigh`, `max`, `ultra`; provider-defined labels are accepted |
| `--reasoning-cycle <LEVELS>` | Levels for `Ctrl+T` cycling (comma-separated known or provider-defined labels)                                                  |
| `--fast`                     | Request accelerated inference when the model supports it (see `fast_mode`)                                                      |
| `--no-tool-calling`          | Disable tools (chat-only)                                                                                                       |
| `--system-prompt <PROMPT>`   | Override the system prompt (string or file path)                                                                                |
| `--no-system-prompt`         | Disable system prompt and AGENTS.md                                                                                             |
| `--set <KEY=VALUE>`          | Override a config setting (repeatable; see [Settings](../customize/settings.md) for valid keys)                                 |

Models that don't support reasoning ignore the effort setting. If a model
advertises its supported levels, an unsupported level is rejected. See
[Providers and models](../customize/providers.md#mode-and-reasoning).

## Config

| Flag              | Description                                                                                         |
| ----------------- | --------------------------------------------------------------------------------------------------- |
| `--config <PATH>` | Load the user config from `PATH`: a directory laid out like `~/.config/smelt`, or a single Lua file |
| `--clean`         | Load no user config and no project `.smelt/` config; conflicts with `--config`                      |
| `--lua <CODE>`    | Run `CODE` after all config loads (repeatable, in order)                                            |

These flags work before or after a subcommand, so `smelt config check` and
`smelt upgrade` read the same config the session would. A restart keeps them.
See [Other configs](../customize/index.md#other-configs).

## Sampling

| Flag                   | Description              |
| ---------------------- | ------------------------ |
| `--temperature <TEMP>` | Sampling temperature     |
| `--top-p <VALUE>`      | Top-p (nucleus) sampling |
| `--top-k <VALUE>`      | Top-k sampling           |

## Sessions

| Flag                        | Description                                                        |
| --------------------------- | ------------------------------------------------------------------ |
| `-r, --resume [SESSION_ID]` | Resume a session (picker if no ID)                                 |
| `--ephemeral`               | Do not save this session or show it in resume lists                |
| `-w, --worktree [NAME]`     | Start in a managed git worktree, optionally named `NAME`           |

With `--worktree` and no name, smelt generates a memorable random name and
creates an unused worktree before startup. Explicit names are normalized to a
lowercase filesystem-safe form and deduplicated. Unless configured otherwise,
worktrees live under `<repo>/.worktrees/`; the default base is `main`, then
`master`, then `HEAD`. Set `smelt.settings.worktree_root` to choose another root.
See [Managed worktrees](../guide/parallel.md#work-in-worktrees).

Headless runs are saved too. With `--headless`, `--resume` needs a session id.
See [Headless sessions](../guide/headless.md#sessions).

## Runtime

| Flag                  | Description                                                                                                                             |
| --------------------- | --------------------------------------------------------------------------------------------------------------------------------------- |
| `--version` / `-v`    | Print the smelt build identity (same as `/version`)                                                                                     |
| `--headless`          | No TUI; requires a message, `--prompt-file` or `--control`. See [Headless](../guide/headless.md).                                       |
| `--control`           | Accept [local control](../guide/control.md). With `--headless`, stay running between prompts. Incompatible with `--acp` and `--format`. |
| `--acp`               | Run smelt as an [Agent Client Protocol (ACP) agent](../guide/editors.md) over stdio.                                                    |
| `--format <FORMAT>`   | Headless output format: `text` (default) or `json` (JSONL events)                                                                       |
| `--verbose`           | Show tool output in headless mode                                                                                                       |
| `--color <WHEN>`      | Color output: `auto` (default), `always`, `never`                                                                                       |
| `--log-level <LEVEL>` | `debug`, `info`, `warn`, `error` (default: `info`)                                                                                      |
| `--bench`             | Print timing summary on exit                                                                                                            |

## Exit status

- `0`: Success.
- `1`: Runtime, storage, authentication, config or health-check failure.
- `2`: Invalid arguments or incompatible flags.
- `3`: Headless turn failed after it started.
- `130`: Headless turn interrupted.

Headless shell escapes return the child command's status. See
[Headless exit codes](../guide/headless.md#exit-codes).
