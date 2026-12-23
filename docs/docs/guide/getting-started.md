---
title: "Install and get started"
description: "Install smelt on Linux, macOS or Windows, connect a model and learn the modes and main keys."
---

# Getting started

Install smelt and connect a model.

## Install

=== "Install script"

    On Linux or macOS, install the latest release into `~/.local/bin`:

    ```bash
    curl -fsSL https://smeltagent.dev/install.sh | sh
    ```

    The script checks the download against the release's `SHA256SUMS`. Set
    `SMELT_VERSION=v0.6.0` for a certain release or `SMELT_INSTALL_DIR` for
    another folder.

=== "Prebuilt binaries"

    Download the binary for Linux or macOS (`x86_64` or `aarch64`), or Windows
    (`x86_64`), from
    [GitHub Releases](https://github.com/leonardcser/smelt/releases). The Linux
    binaries run on any distribution.

    Linux and macOS:

    ```bash
    tar xzf smelt-*.tar.gz
    sudo mv smelt /usr/local/bin/
    ```

    Windows PowerShell:

    ```powershell
    tar xzf smelt-x86_64-pc-windows-msvc.tar.gz
    New-Item -ItemType Directory -Force "$HOME\.local\bin"
    Move-Item .\smelt.exe "$HOME\.local\bin\smelt.exe"
    # Add $HOME\.local\bin to your user PATH if it is not already present.
    ```

=== "From source"

    ```bash
    cargo install --locked --git https://github.com/leonardcser/smelt.git smelt-agent
    ```

On Linux, also install the `bubblewrap` package. The agent's commands then run in
a [sandbox](../reference/permissions.md#the-sandbox). Without it, every command
asks first.

smelt [updates itself](../reference/cli.md#smelt-upgrade) in the background.

## Sign in and pick a model

Run `smelt` for a guided setup, or connect a provider yourself:

=== "Subscription"

    ChatGPT (Codex), GitHub Copilot or Kimi Code:

    ```bash
    smelt auth
    smelt
    ```

=== "Claude Code"

    smelt finds [Claude Code](../customize/providers.md#claude-code) on `PATH`.

    ```bash
    claude auth login
    smelt
    ```

=== "ACP agent"

    Register an ACP agent such as Antigravity in `init.lua` and sign in with
    its own CLI. See [ACP agents](../customize/providers.md#acp-agents).

=== "API key"

    With `OPENAI_API_KEY` set:

    ```bash
    smelt --model gpt-6.2-sol --api-base https://api.openai.com/v1 --api-key-env OPENAI_API_KEY
    ```

=== "Local model"

    For Ollama, use a model from `ollama list`:

    ```bash
    smelt --model qwen4:35b-a3b --api-base http://localhost:11434/v1
    ```

Switch models with `/model`. To keep an API key or a local model for the next start, add it
to your [config](../customize/providers.md).

## Modes and keys

smelt starts in **Read** mode: it reads freely and asks before it changes
anything. Press `Shift+Tab` for **Write** mode, in which it edits the project
without asking. [Choose how much the agent may do](prompts.md#choose-how-much-the-agent-may-do)
explains every mode.

| Key           | Action                                    |
| ------------- | ----------------------------------------- |
| `Enter`       | Send, or queue while the agent works      |
| `Shift+Enter` | New line                                  |
| `@`           | Attach a file                             |
| `/`           | Run a [command](../reference/commands.md) |
| `Esc Esc`     | Stop the agent                            |
| `F1`          | Show every key                            |

## Next steps

- [Prompts](prompts.md): attach files and images, and pick a mode.
- [Review changes](review.md): read, stage and commit what the agent did.
- [Sessions and long tasks](sessions.md): steer, resume and rewind.
- [Configure](../customize/index.md): settings, models, themes and keys.
- [Plugins](../extend/index.md): add tools, commands and views in Lua.
