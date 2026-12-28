---
title: "CLI reference"
description: "The smelt command line: flags for the session, model, agent, config and output, plus every command and exit code."
---

# CLI

```bash
smelt [flags] [message]
smelt <command> [flags]
```

A message is sent at startup. Flags win over your config, and `smelt --help` lists them.

## Flags

### Session

| Flag                    | Description                                                                                     |
| ----------------------- | ----------------------------------------------------------------------------------------------- |
| `--prompt-file <PATH>`  | Read the message from a UTF-8 file instead. It keeps long or private text off the command line. |
| `-r, --resume [ID]`     | [Resume a session](../guide/sessions.md#resume-a-session), or pick one if there is no id        |
| `--ephemeral`           | Do not save the session                                                                         |
| `-w, --worktree [NAME]` | Start in a new [managed worktree](../guide/parallel.md#work-in-worktrees)                       |
| `-C, --cwd <PATH>`      | Start in another directory                                                                      |

### Model

| Flag                         | Description                                                                                          |
| ---------------------------- | ---------------------------------------------------------------------------------------------------- |
| `-m, --model <MODEL>`        | Model to use, as `provider/model`. With `--api-base`, the name the server uses.                      |
| `--reasoning-effort <LEVEL>` | `off`, `low`, `medium`, `high`, `xhigh`, `max`, `ultra` or a level of the provider                   |
| `--reasoning-cycle <LEVELS>` | Levels for `Ctrl+T`, separated by commas                                                             |
| `--fast`                     | Use faster inference if the model has it                                                             |
| `--api-base <URL>`           | Address of the API                                                                                   |
| `--api-key-env <VAR>`        | Environment variable with the API key                                                                |
| `--type <TYPE>`              | [Provider type](../customize/providers.md#provider-types). By default, smelt tells from the address. |
| `--temperature <TEMP>`       | Sampling temperature                                                                                 |
| `--top-p <VALUE>`            | Top-p sampling                                                                                       |
| `--top-k <VALUE>`            | Top-k sampling                                                                                       |

### Agent

| Flag                       | Description                                                              |
| -------------------------- | ------------------------------------------------------------------------ |
| `--mode <MODE>`            | Starting [mode](permissions.md#modes): `read`, `plan`, `write` or `yolo` |
| `--mode-cycle <MODES>`     | Modes for `Shift+Tab`, separated by commas                               |
| `--no-tool-calling`        | Chat only, without tools                                                 |
| `--system-prompt <PROMPT>` | Replace the system prompt with this text or file                         |
| `--no-system-prompt`       | Send no system prompt and no `AGENTS.md`                                 |

### Config

| Flag                | Description                                                                          |
| ------------------- | ------------------------------------------------------------------------------------ |
| `--set <KEY=VALUE>` | Change a [setting](../customize/settings.md#all-settings). Can be repeated.          |
| `--config <PATH>`   | Use [another config](../customize/index.md#other-configs): a directory or a Lua file |
| `--clean`           | Use no config of yours or of the project                                             |
| `--lua <CODE>`      | Run Lua after the config. Can be repeated.                                           |

These also work with a command, such as `smelt config check --clean`.

### Without a terminal and output

| Flag                    | Description                                                                                                                  |
| ----------------------- | ---------------------------------------------------------------------------------------------------------------------------- |
| `--headless`            | Answer one message [without the UI](../guide/headless.md), then exit. Needs a message or `--prompt-file`.                    |
| `--control`             | Let [other programs](../guide/control.md) drive the session. Not with `--headless` or `--acp`.                               |
| `--host <DESTINATION>`  | Run the session [on another machine](../guide/sessions.md#use-a-session-on-another-machine) and show it here                 |
| `--detached`            | Run the session [without a terminal](../guide/control.md#in-the-background) until one shows it with `--resume`               |
| `--preview`             | With `--resume`, show a running session [inside another program](../guide/sessions.md#show-a-session-inside-another-program) |
| `--idle-exit <SECONDS>` | End a detached session after this long without work and without a terminal                                                   |
| `--format <FORMAT>`     | Headless output: `text` (default) or `json`                                                                                  |
| `--verbose`             | Show the output of tools in headless mode                                                                                    |
| `--color <WHEN>`        | `auto` (default), `always` or `never`                                                                                        |
| `--acp`                 | Run as an [ACP agent](../guide/editors.md) for an editor                                                                     |
| `--log-level <LEVEL>`   | `debug`, `info` (default), `warn` or `error`                                                                                 |
| `--bench`               | Print timings on exit                                                                                                        |
| `-v, --version`         | Print the version                                                                                                            |

## Commands

| Command                                            | Description                                                                      |
| -------------------------------------------------- | -------------------------------------------------------------------------------- |
| `smelt auth`                                       | Add a provider, sign in or sign out                                              |
| `smelt config default`                             | Print an example `init.lua` with every setting                                   |
| `smelt config check`                               | Load your config and report errors                                               |
| `smelt models [--json]`                            | List model keys and resolved aliases. `--json` includes capabilities and prices. |
| [`smelt diff`](#smelt-diff-files-and-search)       | Review changes                                                                   |
| [`smelt edit`](#smelt-diff-files-and-search)       | Edit a file                                                                      |
| [`smelt open`](#smelt-diff-files-and-search)       | View a file                                                                      |
| [`smelt files`](#smelt-diff-files-and-search)      | Find files by name                                                               |
| [`smelt search`](#smelt-diff-files-and-search)     | Search in files                                                                  |
| [`smelt export`](#smelt-export)                    | Export a session as JSONL                                                        |
| [`smelt session`](#smelt-session)                  | Check, back up or complete sessions                                              |
| [`smelt session`](#live-sessions), `smelt control` | Read and drive running sessions                                                  |
| [`smelt status`](#smelt-status)                    | Show what running smelt processes do                                             |
| [`smelt upgrade`](#smelt-upgrade)                  | Install the newest version                                                       |

### smelt diff, files and search

```bash
smelt diff main..feature -- crates/tui
smelt open server.log:42
smelt edit src/main.rs:42
smelt files config
smelt search --git "fn main"
```

These do the same as `/diff`, `/open`, `/edit`, `/files` and `/search`, without an agent, and take the
same options. See [Review changes](../guide/review.md) and [Files](../guide/files.md). Put a
query that starts with `-` after `--`.

### smelt export

```bash
smelt export history <SESSION> -o session.jsonl
smelt export requests <SESSION>
```

`history` is the conversation, and `requests` what smelt stored about each request to a
provider. `<SESSION>` is an id or the start of one.

| Flag                  | Description                               |
| --------------------- | ----------------------------------------- |
| `-o, --output <PATH>` | File to write. Defaults to the terminal.  |

The [`request_audit`](../customize/settings.md#request_audit) setting says what is stored about
requests. The environment variable `SMELT_REQUEST_AUDIT` wins over it.

| Value     | Stored                                                                                 |
| --------- | -------------------------------------------------------------------------------------- |
| `summary` | Timing, token, cost and size metadata (default)                                        |
| `full`    | The full requests and responses too, with your prompts, code and tool results          |
| `off`     | Nothing new                                                                            |

### smelt session

| Command                              | Description                                                                               |
| ------------------------------------ | ----------------------------------------------------------------------------------------- |
| `smelt session doctor [ID] [--json]` | Check the session database, and the size of one session                                   |
| `smelt session backup <OUTPUT>`      | Copy all sessions to a new file. It never overwrites one.                                 |
| `smelt session complete`             | Mark the session as completed, until it works again. Run it from the agent's `bash` tool. |

`doctor` and `backup` are safe while smelt runs, and `doctor` exits with 1 if it finds a
problem.

`complete` is for workflows that watch [`smelt status`](#smelt-status). The session
becomes `completed` when the turn succeeds with nothing queued, and any new work clears
it. It needs Unix.

### Live sessions

These read and drive sessions with [control](../guide/control.md) on, through `smelt --control`
or `/control on`. Add `--json` to print JSON. `<SESSION>` is an ID, or `HOST/ID`
[on another machine](../guide/control.md#from-another-machine).

| Command                                                         | Description                                                                                                        |
| --------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------ |
| `smelt session list [--host HOST]`                              | List all running sessions                                                                                          |
| `smelt session start [TASK] [--wait] [--key KEY] [--host HOST]` | Start one [in the background](../guide/control.md#in-the-background) and print its ID, or its answer with `--wait` |
| `smelt session start --resume ID [TASK] [--wait]`               | Continue one in the background                                                                                     |
| `smelt session watch [SESSION [--events]] [--host HOST]`        | Follow changes, as JSON Lines                                                                                      |
| `smelt session get <SESSION> [RESOURCE]`                        | Show a session, or one resource of it                                                                              |
| `smelt session last <SESSION>`                                  | Show the last answer                                                                                               |
| `smelt session send <SESSION> <TEXT> [--wait] [--key KEY]`      | Send a message                                                                                                     |
| `smelt session wait <SESSION> <SUBMISSION>`                     | Wait for the result of a message                                                                                   |
| `smelt session withdraw <SESSION> <SUBMISSION>`                 | Take back a queued message                                                                                         |
| `smelt session ask <SESSION> <TEXT>`                            | Ask a side question                                                                                                |
| `smelt session steer <SESSION> <TEXT> [--turn ID]`              | Steer the running turn                                                                                             |
| `smelt session cancel <SESSION> [--turn ID]`                    | Stop the running turn                                                                                              |
| `smelt session run <SESSION> <COMMAND> [ARG...]`                | Run a [command](commands.md)                                                                                       |
| `smelt session approve <SESSION> <REQUEST>`, `deny`             | Answer a permission request                                                                                        |
| `smelt session restart <SESSION>`                               | Restart the session                                                                                                |
| `smelt session stop <SESSION> [--now]`                          | End the session, even if it is busy                                                                                |
| `smelt control --stdio`, `--public-key`                         | Speak [JSON-RPC](control-protocol.md), or print the approver key                                                   |
| `smelt control --share HOST --as NAME`                          | Let agents on another machine [message the sessions here](../guide/control.md#let-another-machine-reach-yours)     |

The resources are `models`, `providers`, `modes`, `usage`, `permissions`, `commands`, `requests`,
`submissions`, `turns` and `messages`. Some take options:

- `messages [--last N] [--before CURSOR]`
- `turns [TURN] [--after TURN] [--limit N]`
- `submissions [ID]`
- `usage [--refresh PROVIDER]`

### smelt status

```bash
smelt status --all
smelt status --pid 4242 --json
```

For status bars, window managers and scripts. It holds no credentials.

| Flag          | Description                                     |
| ------------- | ----------------------------------------------- |
| `--all`       | List every running smelt                        |
| `--pid <PID>` | Show one process                                |
| `--json`      | Print JSON                                      |
| `--file`      | With `--pid`, print the path of its status file |
| `--dir`       | Print the directory of the status files         |

The files change only when the status does, so you can watch the directory.
`--all` warns on stderr about each smelt of another version whose status it
can't read.

Each peer has a full session `id`, counts of messages queued (`sent` and
`received`) and `last_activity_ms` (Unix milliseconds). Counts reset on restart
or when a peer leaves the list. IDs do not include a machine name. The list
contains no message text and is omitted from messages-only shares.

| JSON field                               | Description                                                                                  |
| ---------------------------------------- | -------------------------------------------------------------------------------------------- |
| `state`                                  | `idle`, `busy`, `waiting`, `completed` or `needs_attention`                                  |
| `reason`                                 | `permission`, `question`, `turn_complete`, `error`, `auth`, `setup` or `interrupted`, if any |
| `state_since_ms`, `updated_at_ms`        | When the state began, and the last change                                                    |
| `windows`                                | Processes here whose terminals show the session, the latest last. None in the background     |
| `attachable`                             | Whether `smelt --resume` can show it in another terminal                                     |
| `ready`                                  | Whether it launched with all it needs                                                        |
| `focused`                                | Whether its terminal has focus                                                               |
| `running_procs`, `running_agents`        | Number of background commands and subagents                                                  |
| `workspace.cwd`, `workspace.root`        | Working directory, and its Git checkout                                                      |
| `workspace.project`                      | Name of the project                                                                          |
| `workspace.branch`, `workspace.worktree` | Git branch, and name of the linked worktree, if any                                          |
| `session.id`, `session.parent_id`        | Id of the session, and of the one it was forked from                                         |
| `session.started_by`                     | ID of the session that started this one, if known                                            |
| `session.headless`                       | `true` for a headless run, including an ephemeral one. You cannot attach to it               |
| `session.peers`                          | Up to 16 recent message peers, newest first. Omitted when empty                              |
| `session.title`, `session.slug`          | Title and short name, once there is one                                                      |
| `session.mode`, `session.model`          | Current mode and model                                                                       |
| `session.resolved_model`                 | Model that `session.model` stands for, if it is an alias                                     |
| `session.reasoning`                      | Current reasoning effort, or `off`                                                           |
| `session.created_at_ms`                  | When the session was created                                                                 |
| `control`                                | How to [control](control-protocol.md) the session, if it is on                               |
| `schema`, `app`, `version`, `pid`        | Version of this format, and the process that runs the session                                |

A session is `waiting` while a background command runs whose result the agent needs.
Servers started with `background_no_followup` do not count.

### smelt upgrade

| Command                | Description                                      |
| ---------------------- | ------------------------------------------------ |
| `smelt upgrade`        | Install the newest version                       |
| `smelt upgrade check`  | Check for one without installing it              |
| `smelt upgrade status` | Show the progress, or the result of the last run |

| Flag                 | Description                                                                       |
| -------------------- | --------------------------------------------------------------------------------- |
| `--background`       | Return at once                                                                    |
| `--channel stable`   | Use the latest release                                                            |
| `--channel unstable` | Use the last commit of `main` that passed its tests                               |
| `--policy auto`      | Install only what [automatic upgrades](#turn-off-automatic-upgrades) would        |
| `--json`             | Print JSON                                                                        |

smelt also upgrades on its own: it checks at startup and every hour, and installs in the
background. Open sessions [restart](#restart) into the new version once nothing runs and you
have left the terminal.

This needs write access to the directory of `smelt`, as in `~/.local/bin`. For
`/usr/local/bin`, run `sudo smelt upgrade`. A smelt that you built yourself, also with
`cargo install`, only tells you. After one `smelt upgrade` it installs new versions on its own.

The unstable channel only upgrades published builds: releases and builds of `main`. It never replaces
a smelt that you built yourself, since that may come from another branch. Install a release first to
use it.

#### Restart

| Command           | Description                                                      |
| ----------------- | ---------------------------------------------------------------- |
| `/restart`        | Restart this session, and go on with its running turn            |
| `/restart now`    | Restart now, and stop its turn, commands, programs and agents    |
| `/restart all`    | The same as `/restart` in every open session                     |
| `/restart cancel` | Stay on the running version                                      |
| `/upgrade status` | Show the installed version and what this session still waits for |

- A session resumes where it was, with its flags, the unsent prompt, the stash and queued messages.
- During a turn, `/restart` waits until the next model request and continues the turn from there.
  An agent such as Claude Code can't stop halfway, so there it waits for the end of the turn.
- After a crash, the turn counts as interrupted. Press `Enter` on an empty prompt to continue it. No
  tool runs again by itself.
- It waits for commands and agents that report back, and for
  [programs in windows](../extend/ui.md#programs-in-windows). Servers and other
  `background_no_followup` commands are stopped and run again.
- Sessions also notice other installs, such as `cargo install`. They only move by themselves from one
  published build to another that is not older. For a smelt that you built yourself, run `/restart`.

#### Turn off automatic upgrades

Add this to [`init.lua`](../customize/index.md#your-config):

```lua
smelt.settings.autoupgrade = "off"
```

Use `"notify"` to only hear about new versions, or `"install"` to install them without
restarting your sessions. See [`autoupgrade`](../customize/settings.md#autoupgrade).

## Exit codes

| Code  | Meaning                                                                         |
| ----- | ------------------------------------------------------------------------------- |
| `0`   | Success                                                                         |
| `1`   | An error in smelt, your config, sign-in or a session, or a failed check         |
| `2`   | Wrong flags or arguments                                                        |
| `3`   | Headless: the turn failed, or the model gave no usable answer after two retries |
| `130` | Headless: interrupted                                                           |

A headless run without a message exits with `1`, and so does one whose message is a slash
command or a `!` shell command.
