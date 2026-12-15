<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/docs/logo-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="docs/docs/logo-light.svg">
    <img src="docs/docs/logo-dark.svg" alt="smelt logo" width="360">
  </picture>
</p>

<p align="center">
  <strong>A lightweight coding agent for your terminal.</strong>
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

## Why smelt?

- **Fast and light.** Ready to type in 24 ms with 22 MiB of memory at launch.
- **Composable by design.** Rebuild how smelt looks and behaves with Lua.
- **Vim motions.** Use the same motions in both the prompt and the transcript.

<p align="center">
  <img src="assets/demo.gif" alt="smelt running a coding task in the terminal" width="800">
</p>

## Install

**Linux and macOS** (`~/.local/bin`)

```bash
curl -fsSL https://smeltagent.dev/install.sh | sh
```

**Windows**

Download the [latest release](https://github.com/leonardcser/smelt/releases/latest),
extract it, and put `smelt.exe` on your `PATH`.

**Build from source** (Rust and Cargo)

```bash
cargo install --locked --git https://github.com/leonardcser/smelt.git smelt-agent
```

> [!NOTE]
> smelt is in beta. Interfaces may change before 1.0.

## Providers

- **ChatGPT, GitHub Copilot, or Kimi Code:** `smelt auth`
- **Claude Code:** `claude auth login`, then select a model in `/model`.

For a local model with Ollama:

```bash
smelt --model qwen3.6:27b --api-base http://localhost:11434/v1
```

See [provider setup](https://smeltagent.dev/guide/getting-started/#sign-in-and-pick-a-model) for API keys and ACP agents.

## Benchmarks

Seven terminal agents ran the same scripted tasks from December 11 to 13, 2026.
Lower is better in every column.

| Agent       | Memory (64 turns) |  Startup | CPU (5 min idle) |
| ----------- | ----------------: | -------: | ---------------: |
| **smelt**   |        **93 MiB** |    24 ms |       **0.6 ms** |
| fx          |           183 MiB | **5 ms** |            41 ms |
| pi          |           188 MiB |   266 ms |            96 ms |
| Claude Code |           207 MiB |    95 ms |           141 ms |
| Codex       |           389 MiB |    22 ms |            49 ms |
| omp         |           665 MiB |   132 ms |            1.6 s |
| opencode    |           683 MiB |   249 ms |           960 ms |

See the [benchmark methodology](https://smeltagent.dev/guide/benchmarks/)
and [full results](https://leonardcser.github.io/harness-lab/resources/).

## License

[MIT](LICENSE).
