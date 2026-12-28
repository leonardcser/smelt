---
title: "Headless mode and CI"
description: "Run the smelt coding agent without the TUI in scripts, CI pipelines and pre-commit hooks: flags, permissions, output formats, exit codes and sessions."
---

# Headless and CI

`--headless` runs one message without the UI, prints the answer and exits. Use it in
scripts, CI and pre-commit hooks. To keep a session running and send it more work, add
`--control`: see [Control a session](control.md).

Pass a message or a prompt file. Without either, smelt exits 1.

```bash
smelt --headless "explain this codebase"
smelt --headless "summarize @src/main.rs" > summary.txt
smelt --headless --prompt-file task.txt
```

A message can attach files with `@`, as in the prompt. Slash commands and `!` shell commands
fail: smelt exits 1 without asking the model.

## In CI

```bash
smelt --headless --mode write --color=never \
  --model openai/gpt-6.2-sol \
  "run cargo clippy and fix any warnings" 2> smelt.log
```

You need no config file: `--api-base` and `--api-key-env` name a provider for one run.

```bash
smelt --headless \
  --api-base https://api.openai.com/v1 \
  --api-key-env OPENAI_API_KEY \
  --model gpt-6.2-sol \
  "fix the failing tests"
```

All other [flags](../reference/cli.md#flags) work too.

## Permissions

Nobody can answer, so calls that would ask are denied, and the model is told why. Pick a
[mode](prompts.md#choose-how-much-the-agent-may-do) that allows enough:

- `--mode write` can edit the checkout, and run builds and tests in the sandbox. Good for CI.
- `--mode yolo` can do everything. Use it in a container.

To allow single calls, [customize the policy](../reference/permissions.md#customize-the-policy).

## Output

| Format           | stdout                                  | stderr                                             |
| ---------------- | --------------------------------------- | -------------------------------------------------- |
| `--format text`  | The final answer, or nothing on failure | Thinking, one line per tool call, cost and errors  |
| `--format json`  | One JSON event per line                 | Nothing of the turn                                |

With `--verbose`, text mode also shows what tools print. In a terminal, the answer goes to
stderr with the rest.

### JSON events

```bash
smelt --headless --format json "fix the bug" \
  | jq -c 'select(type == "object" and has("TurnComplete"))'
```

The first event is `{"Session":{"id":"..."}}`, and the last `TurnComplete` or
`TurnError`.

Streamed text is a draft until `"ResponseDraftAccepted"`. On `"ResponseDraftRejected"`,
drop the text, reasoning and tool calls since the last accepted one: a retry follows.
Helper requests, such as compaction, have an id:
`{"EngineAskDraftRejected":{"id":42}}` drops only the `EngineAskDelta` output of that id.

## Sessions

Runs are saved, and text mode prints the session id on stderr. Continue one with
`--resume`, or skip saving with `--ephemeral`:

```bash
smelt --headless "find the flaky test"              # stderr: session 3f2a...
smelt --headless --resume 3f2a... "now fix it"
```

Long runs [compact](sessions.md#long-conversations) on their own.

To send more than one message, or to look at the session while it works, start it
[in the background](control.md#in-the-background) instead.

## Configuration

Your `init.lua` runs too. What it sets up for the UI, such as keys and the statusline, does
nothing here. A call that needs the UI after the config loaded is an error. To load
something only for one of them, check `smelt.frontend.is_interactive()`.

Change a setting for one run with `--set`:

```bash
smelt --headless --set autoupgrade=off "fix the failing tests"
```

## Exit codes

A run exits with `0` when the turn succeeded and `3` when it failed. See
[all exit codes](../reference/cli.md#exit-codes).
