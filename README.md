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

**smelt is a lightweight coding agent for your terminal.**

## Why smelt?

- Ready to type in 24 ms, using 22 MiB of memory at launch.
- Use Claude Code, Codex, GitHub Copilot, or a local model.
- Change tools, keys, and the UI in Lua without restarting.
- Use Vim motions in both the prompt and the transcript.
- Stays fast in sessions with thousands of messages.

<p align="center">
  <img src="assets/demo.gif" alt="smelt running a coding task in the terminal" width="800">
</p>

## Quick start

On Linux or macOS, install smelt into `~/.local/bin`:

```bash
curl -fsSL https://smeltagent.dev/install.sh | sh
```

On Windows, download the [latest release](https://github.com/leonardcser/smelt/releases/latest),
extract it, and put `smelt.exe` on your `PATH`.
[More install options](https://smeltagent.dev/guide/getting-started/#install)

Run `smelt` in your project directory. If prompted, choose a provider and sign
in. Then type a request and press `Enter`:

> Where does this project start, and how do I run the tests?

smelt starts in **Read** mode and asks before editing files. Press `Shift+Tab`
to switch modes, type `/model` to change models, or press `F1` for help.

> [!NOTE]
> smelt is in beta. Interfaces may change before 1.0.

## Choose a provider

- **ChatGPT, GitHub Copilot, or Kimi Code:** Run `smelt auth` to sign in once
  with your subscription.
- **[Claude Code](https://smeltagent.dev/customize/providers/#claude-code):**
  Run `claude auth login`, then pick a Claude Code model in `/model`. Claude Code
  runs the agent and handles authentication. smelt provides the UI and permissions.
- **[ACP agents](https://smeltagent.dev/customize/providers/#acp-agents):** Register
  an agent such as Antigravity in `init.lua` and sign in with its CLI.

For an **OpenAI-compatible endpoint**, pass the model and server URL directly:

```bash
# Local model with Ollama
smelt --model qwen3.6:27b --api-base http://localhost:11434/v1

# OpenAI with your key in OPENAI_API_KEY
smelt --model gpt-5.5 --api-base https://api.openai.com/v1 --api-key-env OPENAI_API_KEY
```

## Benchmarks

smelt against six other terminal agents on the same scripted work, measured
from 2026-12-11 to 2026-12-13. Lower is better.

| Measure               | smelt  | Other agents  |
| --------------------- | ------ | ------------- |
| Startup               | 24 ms  | 5 ms - 266 ms |
| CPU in 5 idle minutes | 0.6 ms | 41 ms - 1.6 s |
| Memory after 64 turns | 93 MiB | 183 - 683 MiB |

[Benchmark results and method](https://smeltagent.dev/guide/benchmarks/)

## Learn more

- [Customize smelt](https://smeltagent.dev/customize/) with `~/.config/smelt/init.lua`.
- [Permissions](https://smeltagent.dev/reference/permissions/) explains when smelt asks for approval.
- [Why smelt](https://smeltagent.dev/guide/design/) covers the terminal renderer and other design choices.

## License

MIT, see [LICENSE](LICENSE). Inspired by
[Claude Code](https://github.com/anthropics/claude-code) and
[Neovim](https://github.com/neovim/neovim).
