---
title: "Install and get started"
description: "Install smelt on Linux, macOS or Windows, connect a provider and configure your default mode."
---

# Getting started

## Install

=== "Install script"

    On Linux or macOS, install the latest release into `~/.local/bin`:

    ```bash
    curl -fsSL https://smeltagent.dev/install.sh | sh
    ```

    The script verifies the archive against the release `SHA256SUMS`. Set
    `SMELT_VERSION=v0.6.0` to pin a release or `SMELT_INSTALL_DIR` to install
    somewhere else.

=== "Prebuilt binaries"

    Download the binary for Linux or macOS (`x86_64` or `aarch64`), or Windows
    (`x86_64`), from
    [GitHub Releases](https://github.com/leonardcser/smelt/releases). Linux
    binaries are statically linked and run on any distribution, including
    Alpine.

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

On Linux, install bubblewrap (the `bubblewrap` package) so the agent's commands
run in the [sandbox](../reference/permissions.md#the-sandbox). Without it, every
command asks first.

smelt updates itself in the background. See
[Upgrades](../reference/cli.md#upgrades) to turn that off or update by hand.

## Sign in and pick a model

Run `smelt` for guided setup, or connect a provider directly:

=== "Subscription"

    ChatGPT (Codex), GitHub Copilot or Kimi Code:

    ```bash
    smelt auth
    smelt
    ```

=== "Claude Code"

    smelt detects [Claude Code](../customize/providers.md#claude-code) on `PATH`.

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
    smelt --model gpt-5.5 --api-base https://api.openai.com/v1 --api-key-env OPENAI_API_KEY
    ```

=== "Local model"

    For Ollama, use a model from `ollama list`:

    ```bash
    smelt --model qwen3.6:27b --api-base http://localhost:11434/v1
    ```

Switch models with `/model`. To save a provider in `init.lua`, see
[Recipes](../customize/recipes.md).

## Configuration

smelt starts in [Read mode](../reference/permissions.md) and asks before editing
files. To start new sessions in Write mode instead, add this to
`~/.config/smelt/init.lua` (`%APPDATA%\smelt\init.lua` on Windows):

```lua
smelt.settings.defaults.mode = "write"
smelt.settings.remember.mode = false
```

[Configuration](../customize/index.md) reloads on save. Write mode lets smelt
edit project files without asking for each edit.
