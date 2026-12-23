---
title: "Storage and environment variables"
description: "Where smelt keeps config, state, data and cache on each platform, how credentials are stored, and the environment variables it reads."
---

# Storage and environment

Where smelt keeps its files, and the environment variables it reads.

## Directories

| Directory | Linux and macOS        | Windows                      |
| --------- | ---------------------- | ---------------------------- |
| Config    | `~/.config/smelt`      | `%APPDATA%\smelt`            |
| State     | `~/.local/state/smelt` | `%LOCALAPPDATA%\smelt\state` |
| Data      | `~/.local/share/smelt` | `%LOCALAPPDATA%\smelt\data`  |
| Cache     | `~/.cache/smelt`       | `%LOCALAPPDATA%\smelt\cache` |

The `XDG_*` variables move them on every platform.

## Files

| Path                               | Contents                                                             |
| ---------------------------------- | -------------------------------------------------------------------- |
| `~/.config/smelt/`                 | `early.lua`, `init.lua`, `lua/`, `commands/`, `skills/`, `AGENTS.md` |
| `~/.local/state/smelt/smelt.db`    | Saved sessions, prompt history and token usage                       |
| `~/.local/state/smelt/artifacts/`  | Files owned by a saved session, such as plans                        |
| `~/.local/state/smelt/auth/`       | OAuth credentials for Codex, Copilot and Kimi Code                   |
| `~/.local/state/smelt/recent.json` | Last-used model, mode and reasoning effort                           |
| `~/.local/state/smelt/plugins/`    | State saved by Lua plugins                                           |
| `~/.local/state/smelt/trust.json`  | Hashes of trusted project `.smelt/` directories                      |
| `~/.local/state/smelt/logs/`       | JSONL logs, rotated after 14 days or 100 MB total, oldest first      |
| `~/.local/share/smelt/builtins/`   | Read-only copy of the bundled Lua runtime and type stubs             |
| `~/.local/share/smelt/runtime/`    | Optional overlay searched before the bundled Lua runtime             |
| `~/.cache/smelt/models/`           | Model lists of Codex, Copilot, Kimi Code and Claude Code             |
| `~/.cache/smelt/`                  | HTTP and pricing caches                                              |

## Environment variables

| Variable                                                               | Description                                                                                           |
| ---------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------- |
| `XDG_CONFIG_HOME`, `XDG_STATE_HOME`, `XDG_CACHE_HOME`, `XDG_DATA_HOME` | Override the directory roots                                                                          |
| `XDG_RUNTIME_DIR`                                                      | Where the public process-status files live (see `smelt status`)                                       |
| `SMELT_REQUEST_AUDIT`                                                  | Pin request audit to `off`, `summary` or `full`                                                       |
| `SMELT_CODEX_TOKENS`, `SMELT_COPILOT_TOKENS`, `SMELT_KIMI_CODE_TOKENS` | Full JSON OAuth credential for a provider, for controlled automation                                  |
| `SMELT_RUNTIME_DIR`                                                    | Use a different bundled Lua runtime (for development)                                                 |
| `BRAVE_SEARCH_API_KEY`                                                 | Brave Search key, per [`brave_search_api_key_env`](../customize/settings.md#brave_search_api_key_env) |
| `VISUAL`, `EDITOR`                                                     | [Your own editor](../guide/files.md#use-your-own-editor) (`VISUAL` first)                             |
| `NO_COLOR`, `FORCE_COLOR`, `TERM`, `COLORFGBG`                         | Color output and light/dark detection                                                                 |
| `SMELT_COLOR`                                                          | Pin the color depth to `truecolor` (or `24bit`) or `256`                                              |

The `SMELT_*_TOKENS` variables hold a full login, not only an API key. Keep them out of
your shell history.

## Colors

smelt uses 24-bit color when the terminal says it can, or else the nearest of 256
colors. Over SSH, tmux or mosh that hint often gets lost. If your terminal supports it,
add this to your shell profile:

```bash
export SMELT_COLOR=truecolor
```
