---
title: "Install and get started"
description: "Install smelt on Linux, macOS or Windows, log in with ChatGPT, GitHub Copilot or Kimi Code, run your installed Claude Code or an ACP agent such as Antigravity, or use any OpenAI-compatible endpoint, and run your first prompt."
---

# Getting started

<figure class="term term--keys" style="--cols: 110; --rows: 30" data-replay="../../assets/replays/demo.json" aria-label="smelt finding a failing test, fixing it and rerunning the tests" markdown="0"><pre class="term__screen" aria-hidden="true"></pre></figure>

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

Run `smelt`. The first launch opens a provider wizard. Pick the provider you
already pay for:

=== "Subscription"

    ChatGPT (Codex), GitHub Copilot and Kimi Code use your subscription, with no
    API key. Log in once, then start smelt:

    ```bash
    smelt auth
    smelt
    ```

=== "Claude Code"

    With `claude` on `PATH`, there is no wizard. Its models are ready in
    `/model`:

    ```bash
    claude auth login
    smelt
    ```

    Claude Code provides the agent, tools and context management. smelt
    provides the UI and permissions. See
    [Claude Code](../customize/providers.md#claude-code) for what to expect.

=== "ACP agent"

    Register an ACP agent such as Antigravity in `init.lua` and sign in with
    its own CLI. See [ACP agents](../customize/providers.md#acp-agents).

=== "API key"

    Pass the model, the endpoint and the variable that holds your key:

    ```bash
    export OPENAI_API_KEY=...
    smelt --model gpt-5.5 --api-base https://api.openai.com/v1 --api-key-env OPENAI_API_KEY
    ```

    Any OpenAI-compatible service works the same way, including local servers
    such as Ollama, vLLM and llama.cpp. [Recipes](../customize/recipes.md) has
    setups for Anthropic and local models.

Switch models at any time with `/model`. The [CLI reference](../reference/cli.md)
lists every flag.

## Your first prompt

Type a request and press `Enter`. Point the agent at files with `@`, as in
`explain how @src/pricing.rs applies a discount`.

smelt starts in **Read** mode. The agent reads freely and runs commands in a
read-only sandbox, but asks before it edits files. A dialog shows what it wants
to do. Allow it once, allow it for the session, or deny it with `Esc`:

<figure class="term" style="--cols: 110; --rows: 20" data-replay="../../assets/replays/approval.json" aria-label="The approval dialog for a file edit" markdown="0"><pre class="term__screen" aria-hidden="true"></pre></figure>

A few keys to know:

- `Shift+Tab` cycles the mode: Read, Plan, Write, Yolo.
- Keep typing while it works: `Enter` queues a message, `Ctrl+Enter` steers.
- `Esc Esc` cancels, or rewinds when idle.
- `/` opens the command picker and `F1` shows help.

## Next steps

Put the setup you like in `~/.config/smelt/init.lua`
(`%APPDATA%\smelt\init.lua` on Windows) and run plain `smelt` from then on.
Config changes reload automatically. You rarely need to edit it by hand: ask
the agent to "switch to the ollama provider" or "make the accent color orange",
and the built-in `customize` skill edits and reloads it.

- [Prompts and review](prompts.md): attach files and images, modes, reviewing changes
- [Sessions and long tasks](sessions.md): steering, resume, rewind, compaction, goals
- [Parallel work](parallel.md): worktrees and background commands
- [Recipes](../customize/recipes.md): ready configs for a local model, vim keys, a cautious or hands-off agent
- [Why smelt](design.md): how smelt differs from other coding agents
