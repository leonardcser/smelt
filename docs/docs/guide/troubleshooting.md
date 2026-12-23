---
title: "Troubleshooting"
description: "Fix common smelt problems: no provider or model, config changes not loading, keys not working, clipboard issues, slow shell commands and damaged sessions."
---

# Troubleshooting

Start with `/messages`: it lists every error and warning of the session.

## No provider or model is available

- **Subscription:** run `smelt auth` to see if you are signed in.
- **API key:** check the provider in `init.lua`, and that the variable it names in
  `api_key_env` is set.
- **Claude Code:** `claude` must be on the `PATH`, or set `SMELT_CLAUDE_CODE_EXECUTABLE`
  to it.
- **Same model at two providers:** use the full name, `provider/model`.

## Config changes do not load

Press `F5`, then look at `/messages`. After an error, the last working config stays.

- **`AGENTS.md` and skills** only reload with `F5` or `/reload`, not on save.
- **A project's `.smelt/`** needs [`/trust`](../customize/index.md#project-config) again after
  any change.
- **After an error at startup**, restart once it is fixed, so startup handlers run.
- **`builtins/`** in the [data directory](../reference/storage.md) is a copy. Changes there
  have no effect.

See also the [load order](../customize/index.md#load-order).

## Shift+Enter or Cmd keys do not work

Your terminal may not send them. See [Terminal setup](../reference/keybindings.md#terminal-setup)
for Ghostty and tmux. `Ctrl+J` always inserts a newline, and `Ctrl+Q` always steers.

## The clipboard does not work

If copying does nothing or prints odd characters, your terminal blocks clipboard writes.
Turn off the sync. Pasting with your terminal still works:

```lua
smelt.settings.system_clipboard = false
```

## Images or math show as blocks or text

They need a terminal with Kitty graphics, such as Ghostty or kitty.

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

Press `Ctrl+G` to move it to the [background](parallel.md#run-commands-in-the-background), so the
agent goes on without it. To cancel the agent's work instead, press `Esc Esc`.

## Language-server tools are missing or stale

They come from an [opt-in plugin](../extend/bundled-plugins.md#language-servers). Check
that `init.lua` requires it, that the server is on the `PATH`, and that it is set up for
the file's extension. Then ask the agent to call `language_server_status` for that file.

A server starts when it is first needed, and takes a while to index a large project.

## A saved session looks damaged

Check the database, and copy it before you change anything by hand:

```bash
smelt session doctor
smelt session backup ./sessions-backup.db
```

## Headless tools are denied

Nobody can answer, so what would ask is denied. Use `--mode write` or `--mode yolo`. See
[Headless permissions](headless.md#permissions).
