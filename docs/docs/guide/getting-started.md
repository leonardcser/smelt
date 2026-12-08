---
title: "Install and get started"
description: "Install smelt on Linux, macOS or Windows, log in with ChatGPT, GitHub Copilot or Kimi Code, run your installed Claude Code, or use any OpenAI-compatible endpoint, and run your first prompt."
---

# Getting started

<figure class="term" data-replay="../../assets/replays/demo.json" aria-label="smelt finding a failing test, fixing it and rerunning the tests" markdown="0"><pre class="term__screen" aria-hidden="true"></pre></figure>

## Install

=== "Install Script"

    On Linux or macOS, install the latest release into `~/.local/bin`:

    ```bash
    curl -fsSL https://smeltagent.dev/install.sh | sh
    ```

    The script verifies the archive against the release `SHA256SUMS`. Set
    `SMELT_VERSION=v0.6.0` to pin a release or `SMELT_INSTALL_DIR` to install
    somewhere else.

=== "Prebuilt Binaries"

    Grab the latest binary for Linux or macOS (`x86_64` or `aarch64`), or
    Windows (`x86_64`), from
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

=== "From Source"

    ```bash
    cargo install --locked --git https://github.com/leonardcser/smelt.git smelt-agent
    ```

On Linux, install bubblewrap (the `bubblewrap` package; most desktop
distributions have it) so the agent's commands run in the
[sandbox](../reference/permissions.md#the-sandbox). Without it, every command
asks first.

### Updates

smelt checks for a new release at startup and every hour, and installs it in
the background. Running sessions then restart into it once they are idle:
nothing runs, the prompt is empty, and you have left the terminal. Each one
resumes where it was. `/restart` does it right away.

Set `smelt.settings.autoupgrade = "install"` to keep running sessions on their
version until you restart them, `"notify"` to install only with `/upgrade`, or
`"off"` to stop checking.

Automatic installs need write access to the directory that holds `smelt`.
`~/.local/bin` from the install script works. For `/usr/local/bin`, run
`sudo smelt upgrade`. Source builds only notify.

## Run

Just run `smelt`. The first launch opens a provider wizard. Subscription
providers log in with OAuth and can be used immediately; API-key providers write
a starter `~/.config/smelt/init.lua` (`%APPDATA%\smelt\init.lua` on Windows).
With Claude Code installed, there is no wizard: its models are ready to use.

You can also skip the wizard and configure everything from the command line:

```bash
smelt --model gpt-5.5 --api-base https://api.openai.com/v1 --api-key-env OPENAI_API_KEY
smelt --headless --model gpt-5.5 --api-base https://api.openai.com/v1 \
  --api-key-env OPENAI_API_KEY "summarize @README.md"
smelt --resume              # open the saved-session picker
```

See the [CLI Reference](../reference/cli.md) for every flag.

### Subscription providers

ChatGPT (Codex), GitHub Copilot, and Kimi Code use your existing subscription
without an API key. Log in once, select a provider, then start smelt:

```bash
smelt auth
smelt
```

Claude Code uses its own login:

```bash
claude auth login
smelt
```

With `claude` on `PATH`, its models appear in `/model`. Claude Code provides the
agent, tools, and context management; smelt provides the UI and permissions. See
[Provider setup](../customize/providers.md) for configuration and
[Claude Code](../customize/providers.md#claude-code) for its requirements and limitations.

### API-key providers

These need `--model` and an environment variable or config file:

=== ":fontawesome-brands-openai: OpenAI / OpenRouter"

    ```bash
    export OPENAI_API_KEY=...
    smelt --model gpt-5.5 \
          --api-base https://api.openai.com/v1 \
          --api-key-env OPENAI_API_KEY
    ```

    OpenRouter and other OpenAI-compatible services follow the same shape;
    set `--api-base` to the provider's base URL and swap the model name.

=== ":simple-anthropic: Anthropic"

    ```bash
    export ANTHROPIC_API_KEY=...
    smelt --model claude-opus-4-8 \
          --api-base https://api.anthropic.com/v1 \
          --api-key-env ANTHROPIC_API_KEY
    ```

=== ":simple-ollama: Ollama (local)"

    ```bash
    ollama pull qwen3.6:27b
    smelt --model qwen3.6:27b --api-base http://localhost:11434/v1
    ```

    Any OpenAI-compatible server works (Ollama, vLLM, SGLang, llama.cpp).

## Your first prompt

Type a request and press `Enter`. Point the agent at files with `@`, as in
`explain how @src/pricing.rs applies a discount`:

<figure class="term" data-replay="../../assets/replays/prompt.json" aria-label="A smelt session answering a prompt" markdown="0"><pre class="term__screen" aria-hidden="true"></pre></figure>

smelt starts in read mode. The agent reads freely and runs commands in a
read-only sandbox, but asks before it edits files. A dialog shows what it wants
to do. Choose **allow once**, allow for the **session**, or **deny** (`Esc`).
[Permissions](../reference/permissions.md) explains each mode and the sandbox.

<figure class="term" data-replay="../../assets/replays/approval.json" aria-label="The approval dialog for a file edit" markdown="0"><pre class="term__screen" aria-hidden="true"></pre></figure>

A few keys to know:

- `Shift+Tab` cycles the mode (Read, Plan, Write, Yolo). The status bar shows
  the current one.
- Keep typing while it works: `Enter` queues a message, `Ctrl+Enter` steers.
- `Esc Esc` cancels, or rewinds when idle. `/` opens the command picker and `F1`
  shows help.

## Save your config

Once you have a setup you like, write it to `~/.config/smelt/init.lua`
(`%APPDATA%\smelt\init.lua` on Windows) and run plain `smelt` from then on.
[Recipes](../customize/recipes.md) has the lines to paste for a local model, an
API key, vim keys and more.

Switch models at any time with `/model`. Config changes reload automatically.

!!! tip "Just ask the agent"

    You rarely need to edit config by hand. Ask: "switch to the ollama
    provider", "make the accent color orange" or "add a /standup command". The
    built-in `customize` skill edits your `init.lua` and reloads it.

## Next

- [Common workflows](workflows.md): modes, approvals, steering, sessions, goals
- [Recipes](../customize/recipes.md): copy-paste configs for a local model, vim keys, a cautious or hands-off agent
- [Customize](../customize/index.md): providers, settings, themes, commands
- [Troubleshooting](troubleshooting.md): startup, terminal and config problems
