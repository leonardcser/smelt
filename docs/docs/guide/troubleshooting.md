---
title: "Troubleshooting"
description: "Fix common smelt problems: no provider or model, config changes not loading, keys not working, clipboard issues, slow shell commands and damaged sessions."
---

# Troubleshooting

Start with `/messages` inside the TUI. It collects configuration, provider,
background task, and plugin diagnostics that may have disappeared from the main
transcript. For startup failures, run smelt from a terminal and inspect stderr.

## No provider or model is available

Run `smelt auth` to inspect OAuth-backed providers, or verify the provider block
in `~/.config/smelt/init.lua` and the environment variable named by
`api_key_env`.

```bash
smelt auth
smelt --model provider/model
```

Use a qualified `provider/model` name when two providers expose the same model.
Managed Codex, Copilot, and Kimi Code catalogs load from cache and refresh in the
background, so a newly authenticated model can appear without restarting. If a
requested model remains unavailable, `/messages` and `smelt.model.status()`
show sanitized refresh state without credential values.

Claude Code's models appear when the `claude` executable is on `PATH`, or
`SMELT_CLAUDE_CODE_EXECUTABLE` names it. smelt reuses the list from the last
Claude Code session and asks for it again after Claude Code is updated. Until it
has a list, the picker offers the `sonnet`, `opus` and `haiku` aliases.

## Config changes do not load

Run `/reload` or press `F5`, then open `/messages`. If any file has an error, the
previous working configuration stays active.

Project-local `.smelt/` content also requires trust. Run `/trust` after reviewing
it. Any edit changes its content hash and requires trust again, and until then a
reload skips all of `.smelt/`. Automatic reload watches Lua config by default,
but prompt inputs such as `AGENTS.md`, `SKILL.md`, and a `--system-prompt` file
reload only with `/reload` or `F5`.

If your config failed when smelt started, smelt runs only the bundled runtime
until a reload succeeds. Startup-only handlers, such as those for the launch
`ready` event, do not run again after the fix. Restart smelt to run them.

For plugin development, verify the
[load order and early-phase restrictions](../customize/index.md#load-order). Do not
edit the mirrored `builtins/` tree in the
[data directory](../reference/storage.md); an upgrade
replaces it.

## Modified Enter or Command keys do not work

Some terminals do not distinguish `Shift+Enter`, `Ctrl+Enter`, or Command-key
chords unless CSI-u extended keys are enabled. Use the
[terminal setup examples](../reference/keybindings.md#terminal-setup) for Ghostty
and tmux. `Ctrl+Q` is an alternative steering chord when `Ctrl+Enter` is not
available.

## Clipboard integration is unreliable

smelt uses terminal clipboard integration for kill/yank operations and direct
copy commands. If OSC 52 writes are blocked or visibly corrupt the terminal,
disable synchronization while retaining bracketed paste:

```lua
smelt.settings.system_clipboard = false
```

`/copy` and `/yank` still report an error when no system clipboard backend is
available. Terminal-level `Cmd+V` paste support depends on your terminal.

## Images or math show as blocks or text

smelt uses Kitty graphics only when it detects support.

- **tmux:** add `set -g allow-passthrough all` to your tmux config.
- **SSH:** the remote `TERM` is often `xterm-256color`. With Ghostty, set
  `shell-integration-features = ssh-terminfo`, or force graphics with
  `smelt.settings.kitty_graphics = "on"`.
- **tmux inside tmux:** when tmux runs in a pane of another tmux, such as over
  SSH, both need `allow-passthrough`. The inner tmux cannot see the terminal,
  so set the inner session's `TERM_PROGRAM` to it when you attach:
  `tmux set-environment TERM_PROGRAM ghostty \; attach`.

Set `kitty_graphics = "off"` if graphics draw incorrectly.

## A shell command is taking too long

Press `Ctrl+G` to stop following the agent's foreground `bash` jobs while the
same supervised jobs keep running. `/ps` shows their bounded output and lets you
stop them. Press `Esc Esc` instead when you want to cancel active agent work.

The `bash` tool also keeps a command running in the background after its timeout
by default. It rejects shell `&` because smelt must retain ownership of the
containment boundary to capture output and terminate the entire process tree.

## Language-server tools are missing or stale

The semantic code tools come from the opt-in `smelt.plugins.lsp` plugin. Confirm
that it is required from `init.lua`, its server executable is on `PATH`, and the
file extension matches a configured server. Ask the agent to call
`language_server_status` with the affected file to inspect root selection,
startup state, timeouts, and captured stderr.

Language servers start lazily. Results can be temporarily incomplete while a
server indexes a large workspace. See the
[LSP plugin setup](../extend/tools-and-agent.md#language-server-tools).

## A saved session looks damaged

First run the read-only health check:

```bash
smelt session doctor
smelt session doctor <SESSION> --json
```

Copy the session database before you change anything by hand:

```bash
smelt session backup ./sessions-backup.db
```

See [Session maintenance](../reference/cli.md#session-maintenance).

## Headless tools are denied

Headless mode cannot ask, so every call the mode would ask about is denied. Use
`--mode write` to edit and run commands in the workspace sandbox, `--mode yolo`
for full autonomy, or wrap `smelt.permissions.check` in `init.lua` to allow
specific calls. See [Headless permissions](headless.md#permissions).
