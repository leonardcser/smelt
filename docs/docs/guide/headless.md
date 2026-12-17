---
title: "Headless mode and CI"
description: "Run the smelt coding agent without the TUI in scripts, CI pipelines and pre-commit hooks: flags, permissions, output formats, exit codes and sessions."
---

# Headless and CI

Run the agent without the TUI for scripts, CI pipelines and pre-commit hooks. It
takes one message, does the work, prints the result and exits.

## Usage

```bash
smelt --headless "explain this codebase"
```

Provide a message argument or use `--prompt-file`:

```bash
smelt --headless --prompt-file /runtime/prompt.txt
```

For automation, prefer file input to keep task text out of the process command
line. See [Initial message](../reference/cli.md#initial-message) for the input
rules. Without either input, smelt exits 1.

The message follows the same rules as the TUI input box, including `@file`
attachments:

```bash
smelt --headless "summarize @src/main.rs"
```

Slash commands (`/resume`, `/clear`, etc.) are interactive-only and exit 1 with
`"..." requires interactive mode`. The shell escape (`!cmd`) does work; it runs
the command via `sh -c`, forwards its output, and exits without calling the
model. Its process status matches the child command's exit status; failure to
launch the shell or termination by a signal returns 1.

## Examples

Pipe the final answer to a file:

```bash
smelt --headless "summarize @src/main.rs" > summary.txt
```

Stream structured events for programmatic consumption:

```bash
smelt --headless --format json "fix the bug" \
  | jq -c 'select(type == "object" and has("TurnComplete"))'
```

Use in a CI pipeline, logging stderr for inspection:

```bash
smelt --headless --mode yolo --color=never \
  "run cargo clippy and fix any warnings" 2>smelt.log
```

## Provider and model

Use the same flags as interactive mode:

```bash
smelt --headless \
  --model openai/gpt-5.5 \
  "fix the failing tests"
```

Or override the connection inline:

```bash
smelt --headless \
  --api-base https://api.openai.com/v1 \
  --api-key-env OPENAI_API_KEY \
  --type openai \
  --model gpt-5.5 \
  "fix the failing tests"
```

The API key is read from the env var named by `--api-key-env` (or the configured
provider's `api_key_env`). If authentication isn't resolved at startup, smelt
prints the error to stderr and exits 1 before sending the message.

See the [CLI reference](../reference/cli.md) for the full flag list. Sampling,
reasoning effort, system prompt overrides, and `--set` all work in headless
mode.

## Permissions

Headless mode never prompts: calls the [mode](../reference/permissions.md#modes)
would ask about are denied, and the model is told why. A custom
`smelt.permissions.check` still applies. Interactive-only tools
(`ask_user_question`, `enter_worktree`, `switch_cwd`) are left out of the tool
list.

`--mode write` is a good default for CI: the agent can edit the checkout and run
builds and tests in the sandbox, and anything outside the workspace is denied.

For fully autonomous scripting, combine with `--mode yolo`:

```bash
smelt --headless --mode yolo "fix the failing tests"
```

## Output format

### Text (default)

```bash
smelt --headless "summarize this repo"
```

- **stdout**: only the final assistant answer on success. Failed or interrupted
  turns leave stdout empty.
- **stderr**: thinking, tool activity (one line per call:
  `✓ tool_name(args) (123ms)`), retries, token/cost summary, errors

Use `--verbose` to include tool output on stderr.

When both stdout and stderr are terminals (interactive use), the final message
is printed to stderr so it appears alongside tool output. When either stream is
piped or redirected, the final message goes to stdout. This gives you a clean
answer suitable for files or downstream commands.

### JSON

```bash
smelt --headless --format json "summarize this repo"
```

Every event of the turn is emitted as one JSON value per line (JSONL) to stdout.
Nothing else is written to stdout in this mode: no token summary, no final
message reprint. The stream ends after `TurnComplete` or `TurnError`.

Streamed text is provisional until a `"ResponseDraftAccepted"` event arrives. A
`"ResponseDraftRejected"` event means: discard the text, reasoning and tool-call
drafts of the current attempt (earlier accepted responses and finished tool output
stay). A retry starts a fresh draft.

Helper requests such as compaction summaries have their own drafts keyed by request
id: `{"EngineAskDraftRejected":{"id":42}}` discards only that request's
`EngineAskDelta` output, and `EngineAskResponse` carries its final message or error.

## Configuration

Your `init.lua` runs in headless mode too. Settings work as usual:

```lua
smelt.settings.autoupgrade = "off"
smelt.permissions.paths({ ["/opt/ci-cache"] = "allow" })
```

UI-only APIs still require a terminal UI.

For per-run settings, use `--set`; CLI overrides take precedence over Lua config:

```bash
smelt --headless --mode yolo \
  --set autoupgrade=off \
  "fix the failing tests"
```

If your config fails (syntax error, unknown setting, wrong type, or a UI-only call),
headless exits 1 before running anything.

## Long runs and bad responses

Automatic compaction is always on in headless mode, using the same
`compact_threshold` and `compact_keep_recent_groups` settings as the TUI, so long
tasks don't fail on context limits.

If the model returns a malformed tool call or an empty answer, smelt retries the
request up to twice. If all attempts are unusable the run ends with exit code 3
rather than reporting success.

## Exit codes

| Code | Meaning                                                                                                                           |
| ---- | --------------------------------------------------------------------------------------------------------------------------------- |
| 0    | The model turn or shell escape completed successfully                                                                             |
| 1    | Missing message, startup/auth failure, interactive-only slash command, shell launch failure, or a session that could not be saved |
| 2    | Invalid CLI syntax or option value                                                                                                |
| 3    | The model turn failed after dispatch, including provider, stream, and engine failures                                             |
| 130  | Interrupted by `SIGINT` / `SIGTERM` (Ctrl-C)                                                                                      |

Shell escapes otherwise return the child command's status, so they may return
nonzero codes not listed above. In text mode, model-turn details are written to
stderr. In JSON mode, the stream ends with `TurnError`. On interrupt, smelt sends
a cancel to the engine and exits 130.

## Sessions

Headless runs are saved like interactive ones. Each run reports its session id:
on stderr in text mode, and as a first `{"Session":{"id":"..."}}` line in JSON
mode. Continue a session with `--resume`:

```bash
smelt --headless "find the flaky test"              # stderr: session 3f2a...
smelt --headless --resume 3f2a... "now fix it"
```

`--ephemeral` runs without saving. A run whose session cannot be saved, for
example because another smelt window has it open, exits 1.

## Color

Colors on stderr follow `NO_COLOR`, `TERM=dumb`, `FORCE_COLOR` and TTY detection.
Override with `--color=never|always`.
