---
title: "Headless mode and CI"
description: "Run the smelt coding agent without the TUI in scripts, CI pipelines and pre-commit hooks: flags, permissions, output formats, exit codes and sessions."
---

# Headless and CI

`smelt --headless` runs one prompt, prints the result and exits. Use it in
scripts, CI pipelines and pre-commit hooks.

To keep a session running, use `smelt --headless --control` with an optional
first prompt. Use [local session control](control.md) to send work, run commands
and read results. The rest of this guide covers one-shot runs.

## Usage

Pass a message or a prompt file. Without either, smelt exits 1.

```bash
smelt --headless "explain this codebase"
smelt --headless "summarize @src/main.rs"
smelt --headless --prompt-file /runtime/prompt.txt
```

- `@file` attaches files just as in the terminal.
- [`--prompt-file`](../reference/cli.md#initial-message) keeps prompt text out of the process list.
- Slash commands like `/resume` and `/clear` exit 1 with `"..." requires interactive mode`.
- `!cmd` runs `sh -c` instead of calling the model. smelt forwards the output and returns the command's exit code, or 1 if the shell fails to start or a signal stops it.

## Examples

Pipe the final answer to a file:

```bash
smelt --headless "summarize @src/main.rs" > summary.txt
```

Filter the JSON event stream:

```bash
smelt --headless --format json "fix the bug" \
  | jq -c 'select(type == "object" and has("TurnComplete"))'
```

Save CI logs from stderr:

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

smelt reads the API key from the environment variable named by `--api-key-env`
or the provider's `api_key_env`. If authentication fails at startup, smelt
prints the error to stderr and exits 1 without sending the prompt.

You can also set sampling, reasoning effort, the system prompt and `--set`
options. See the [CLI reference](../reference/cli.md).

## Permissions

One-shot runs never prompt. If the [mode](../reference/permissions.md#modes)
requires confirmation, smelt denies the call and tells the model why. Custom
`smelt.permissions.check` rules still apply. The model can't use
`ask_user_question`, `enter_worktree` or `switch_cwd`.

Use `--mode write` for CI. The agent can edit the checkout and run builds and
tests in the sandbox, but can't work outside the workspace.

For fully autonomous runs, use `--mode yolo`:

```bash
smelt --headless --mode yolo "fix the failing tests"
```

## Output format

### Text (default)

```bash
smelt --headless "summarize this repo"
```

- **Final answer:** On success, smelt prints the answer once to stdout if you pipe or redirect either stream. If both streams go to a terminal, it prints the answer to stderr alongside tool activity. Failed or interrupted turns leave stdout empty.
- **Logs:** stderr shows thinking, retries, token usage, cost, errors and one line per tool call (`✓ tool_name(args) (123ms)`). Add `--verbose` for tool output.

### JSON

```bash
smelt --headless --format json "summarize this repo"
```

stdout contains one JSON event per line (JSONL), ending with `TurnComplete`
or `TurnError`. There's no extra token summary or repeated answer.

- Treat streamed text as a draft until `ResponseDraftAccepted`.
- On `ResponseDraftRejected`, discard this attempt's text, reasoning and tool calls. Keep earlier accepted responses and completed tool output. A retry starts a new draft.
- Track helper requests such as compaction by ID. `{"EngineAskDraftRejected":{"id":42}}` discards only request 42's `EngineAskDelta` output. `EngineAskResponse` gives the final message or error.

## Configuration

Your `init.lua` runs in headless mode too. Settings work as usual:

```lua
smelt.settings.autoupgrade = "off"
smelt.permissions.paths({ ["/opt/ci-cache"] = "allow" })
```

APIs that need the terminal UI raise an error here. Put UI setup, such as
layouts, pickers and window options, behind a check:

```lua
if smelt.frontend.is_interactive() then
  smelt.ui.configure("diff", { placement = "center" })
end
```

In a live session, Lua callbacks can run commands marked `headless = true`,
for example `smelt.cmd.run("reasoning", { "high" })`. External callers also
need `control = true` on the command.

Use `--set` to override Lua settings for one run:

```bash
smelt --headless --mode yolo \
  --set autoupgrade=off \
  "fix the failing tests"
```

Syntax errors, unknown settings, wrong types and UI-only calls in config
make smelt exit 1 before starting work.

## Long runs and bad responses

smelt automatically summarizes older history to stay within context limits.
It uses the same `compact_threshold` and `compact_keep_recent_groups` settings
as the terminal.

For a malformed tool call or empty answer, smelt retries up to twice. If no
attempt succeeds, it exits 3.

## Exit codes

| Code | Meaning                                                                                                                           |
| ---- | --------------------------------------------------------------------------------------------------------------------------------- |
| 0    | The model turn or shell escape completed successfully                                                                             |
| 1    | Missing message, startup/auth failure, interactive-only slash command, shell launch failure, or a session that could not be saved |
| 2    | Invalid CLI syntax or option value                                                                                                |
| 3    | The model turn failed after dispatch, including provider, stream, and engine failures                                             |
| 130  | Interrupted by `SIGINT` / `SIGTERM` (Ctrl-C)                                                                                      |

Shell escapes can return other exit codes. On interrupt, smelt cancels the turn.

## Sessions

smelt saves sessions by default. Find the ID on stderr in text mode or in the
first JSON line (`{"Session":{"id":"..."}}`). Pass it to `--resume`:

```bash
smelt --headless "find the flaky test"              # stderr: session 3f2a...
smelt --headless --resume 3f2a... "now fix it"
```

Resume restores the saved model and reasoning effort unless you override them
at launch. If the saved model is unavailable, smelt warns and keeps the current
model. Headless sessions keep the launcher's permission mode, not the saved one.

`--ephemeral` runs without saving. A run whose session cannot be saved, for
example because another smelt window has it open, exits 1.

## Color

Colors on stderr follow `NO_COLOR`, `TERM=dumb`, `FORCE_COLOR` and TTY detection.
Override with `--color=never|always`.
