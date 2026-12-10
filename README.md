<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/docs/logo-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="docs/docs/logo-light.svg">
    <img src="docs/docs/logo-dark.svg" alt="smelt logo" width="360">
  </picture>
</p>

<p align="center">
  <a href="https://smeltagent.dev/">Documentation</a>
  &nbsp;·&nbsp;
  <a href="https://smeltagent.dev/reference/api/">Lua API</a>
  &nbsp;·&nbsp;
  <a href="https://github.com/leonardcser/smelt/releases">Releases</a>
  &nbsp;·&nbsp;
  <a href="https://github.com/leonardcser/smelt/issues">Issues</a>
</p>

> [!WARNING]
> smelt is beta until 1.0. Interfaces may change between releases, so stay on
> the latest version.

## Why

Most coding agents are heavy and hard to change. smelt installs as one small
binary, uses less memory, and you reshape it with plain Lua files that reload
live.

<p align="center">
  <img src="assets/demo.gif" alt="smelt running a coding task in the terminal" width="800">
</p>

## What's inside

- **Lua plugins.** Edit a Lua file to change keymaps, commands, tools or the UI.
  Changes apply live, with no restart and no build.
- **Own terminal renderer.** Built from scratch for the terminal, so typing and
  scrolling stay instant even in sessions with tens of thousands of messages.
  [Why not `ratatui`?](https://smeltagent.dev/guide/design/#a-terminal-renderer-of-our-own)
- **Vim editor.** The same motions work in the prompt and the transcript, so you
  can search and yank agent output without the mouse.
- **No config needed.** Run with flags, or use `smelt auth` for ChatGPT, GitHub
  Copilot, and Kimi Code.

Why we made these choices, and what they cost:
[Why smelt](https://smeltagent.dev/guide/design/).

## Benchmarks

Lower is better. Median of 3 runs, measured on 2026-11-27.

| Agent       | Install size | Startup  | Memory at start | CPU on a task | Memory after 64 turns |
| ----------- | ------------ | -------- | --------------- | ------------- | --------------------- |
| smelt       | 45 MiB       | 34 ms    | 20 MiB          | 6.2 s         | **104 MiB**           |
| pi          | 397 MiB      | 271 ms   | 103 MiB         | **3.2 s**     | 194 MiB               |
| fx          | **9 MiB**    | **5 ms** | **4 MiB**       | 7.5 s         | 236 MiB               |
| codex       | 503 MiB      | 35 ms    | 124 MiB         | 3.8 s         | 387 MiB               |
| claude code | 384 MiB      | 260 ms   | 187 MiB         | 4.3 s         | 466 MiB               |
| omp         | 294 MiB      | 151 ms   | 232 MiB         | 6.7 s         | 600 MiB               |
| opencode    | 262 MiB      | 287 ms   | 331 MiB         | 5.0 s         | 727 MiB               |

[Method](https://smeltagent.dev/guide/benchmarks/)
· [Full results and code](https://leonardcser.github.io/harness-lab/resources/)

## Install

```bash
curl -fsSL https://smeltagent.dev/install.sh | sh
```

Or grab a prebuilt binary (Linux and macOS on x86_64 and aarch64, Windows on
x86_64) from the [Releases](https://github.com/leonardcser/smelt/releases) page.
Extract the archive and put `smelt` (`smelt.exe` on Windows) on your `PATH`, or
install from source:

```bash
cargo install --locked --git https://github.com/leonardcser/smelt.git smelt-agent
```

## Run

**Subscription providers** (ChatGPT Pro/Plus, GitHub Copilot, Kimi Code):

```bash
smelt auth                          # one-time login
smelt                               # provider auto-detected from credentials
```

**Claude Code** (runs your installed Claude Code agent):

```bash
claude auth login                   # authenticate through Claude Code
smelt                               # claude-code models appear in the picker
```

Claude Code owns authentication, the agent loop, native tools, and context
management. smelt provides the terminal UI, permissions, and additional tools
through MCP. It does not copy subscription credentials or impersonate Claude
Code's API requests. See
[the Claude Code provider docs](https://smeltagent.dev/latest/customize/providers/#claude-code)
for configuration and limitations. smelt is not affiliated with Anthropic.

**ACP agents** such as Antigravity: register the agent in `init.lua` and sign
in with its own CLI. See
[the ACP provider docs](https://smeltagent.dev/latest/customize/providers/#acp-agents).

**API-key providers** (any OpenAI-compatible endpoint):

```bash
# local model via Ollama
smelt --model qwen3.6:27b --api-base http://localhost:11434/v1

# OpenAI, Anthropic, OpenRouter, etc.
smelt --model gpt-5.5 --api-base https://api.openai.com/v1 --api-key-env OPENAI_API_KEY
```

Or just run `smelt` with no arguments and follow the wizard. The default mode
cycle is Read → Plan → Write → Yolo. Plan mode is bundled and autoloaded.
Optional bundled plugins include `which_key`, the local request inspector, and
LSP-backed semantic code tools; enable them from `~/.config/smelt/init.lua`.

## Docs

Full documentation for configuration, Lua API, keybindings, permissions,
providers, and plugin authoring lives at
**[smeltagent.dev](https://smeltagent.dev/)**.

## License

MIT, see [LICENSE](LICENSE). Inspired by
[Claude Code](https://github.com/anthropics/claude-code) and
[Neovim](https://github.com/neovim/neovim).
