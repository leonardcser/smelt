---
title: "Providers and models"
description: "Register OpenAI-compatible, Ollama, ChatGPT, GitHub Copilot, Claude Code, ACP agents such as Antigravity and other providers in smelt, choose models, set reasoning, helper models and per-model options."
---

# Providers and models

ChatGPT, GitHub Copilot, Kimi Code and Claude Code only need a
[sign-in](../guide/getting-started.md#sign-in-and-pick-a-model). Register any other provider
in [`init.lua`](index.md#your-config).

## Local models

Any server that speaks the OpenAI API works. Change the model name to one of yours.

=== "Ollama"

    ```lua
    smelt.provider.register("ollama", {
      type = "openai-compatible",
      api_base = "http://localhost:11434/v1",
      models = { "qwen4:35b-a3b" },
    })

    smelt.settings.defaults = { model = "ollama/qwen4:35b-a3b" }
    smelt.settings.show_cost = false
    ```

=== "llama.cpp, vLLM, SGLang"

    ```lua
    smelt.provider.register("local", {
      type = "openai-compatible",
      api_base = "http://localhost:8080/v1",
      models = {
        {
          name = "my-model",
          -- Tell smelt the context size so compaction triggers at the right time.
          context_window = 32768,
          -- Only if the model takes images.
          input_modalities = { "text", "image" },
        },
      },
    })

    smelt.settings.defaults = { model = "local/my-model" }
    smelt.settings.show_cost = false
    ```

!!! warning "Your own models are text only by default"
    To send images or PDFs to a model you serve yourself, set `input_modalities`, one of the
    [options of a model](#per-model-options).

## API keys

The config names the variable, and the key stays in your environment.

=== "OpenAI"

    ```lua
    smelt.provider.register("openai", {
      type = "openai",
      api_base = "https://api.openai.com/v1",
      api_key_env = "OPENAI_API_KEY",
      models = { "gpt-6.3-astra", "gpt-6.2-sol" },
    })
    ```

=== "Anthropic"

    ```lua
    smelt.provider.register("anthropic", {
      type = "anthropic",
      api_base = "https://api.anthropic.com/v1",
      api_key_env = "ANTHROPIC_API_KEY",
      models = { "claude-opus-5-6", "claude-sonnet-5-6" },
    })
    ```

Then export the key in your shell profile:

```bash
export OPENAI_API_KEY=...
```

## Provider fields

| Field                    | Description                                                                                                                    |
| ------------------------ | ------------------------------------------------------------------------------------------------------------------------------ |
| `type`                   | One of the types below. Defaults to `openai-compatible`.                                                                       |
| `api_base`               | Base URL, without `/chat/completions`, `/responses` or `/messages`                                                             |
| `api_key_env`            | Environment variable holding the API key. Omit for OAuth providers (`codex`, `copilot`, `kimi-code`), `claude-code` and `acp`. |
| `extra_body`             | Default [request fields](#extra-request-fields) for listed `openai-compatible` models.                                         |
| `models`                 | Model names. Optional for OAuth providers, `claude-code` and `acp`, which list their own models.                               |
| `command`, `args`, `env` | The agent an `acp` provider starts.                                                                                            |

## Provider types

| Type                   | Endpoint                               | Works with                                                      |
| ---------------------- | -------------------------------------- | --------------------------------------------------------------- |
| `openai-compatible`    | `/v1/chat/completions`                 | Ollama, vLLM, SGLang, llama.cpp, Google Gemini                  |
| `openai`               | `/v1/responses`                        | OpenAI, OpenRouter                                              |
| `codex`                | ChatGPT backend (OAuth)                | ChatGPT subscription                                            |
| `claude-code`          | Installed Claude Code executable       | [Claude Code](#claude-code)                                     |
| `acp`                  | Agent Client Protocol agent over stdio | Antigravity and other [ACP agents](#acp-agents)                 |
| `anthropic-compatible` | `/v1/messages` with thinking           | Anthropic-compatible APIs                                       |
| `anthropic`            | `/v1/messages` with thinking           | Anthropic                                                       |
| `copilot`              | GitHub Copilot (OAuth)                 | GitHub Copilot subscription                                     |
| `kimi-code`            | Kimi Code (OAuth)                      | Kimi Code subscription                                          |

## Local inference

Use `openai-compatible` with the server's `/v1` URL. smelt reads the context
limit from `/v1/models`. If it's missing, set `context_window` to the number
of tokens the server allows per request.

If tool calls appear as text, check the server's chat template and parser:

- **vLLM:** use `--enable-auto-tool-choice` with `--tool-call-parser`.
- **SGLang:** set `--tool-call-parser` for your model.
- **llama.cpp:** use a tool-capable Jinja template (`--jinja`).

For separate reasoning, check `--reasoning-parser` on vLLM and SGLang or
`--reasoning-format` on llama.cpp. For cache hit counts, enable
`--enable-prompt-tokens-details` on vLLM or `--enable-cache-report` on SGLang.

## Claude Code

Claude Code brings the login, tools and context. smelt brings the interface, the
permission prompts and your own tools. After the
[sign-in](../guide/getting-started.md#sign-in-and-pick-a-model), pick a model in `/model`.

Register it only to limit the models or set a default:

```lua
smelt.provider.register("claude-code", {
  type = "claude-code",
  models = { "sonnet", "opus" },
})
smelt.settings.defaults = { model = "claude-code/sonnet" }
```

Set API keys and endpoints in Claude Code, not here. If `claude` is not on the `PATH`,
set `SMELT_CLAUDE_CODE_EXECUTABLE`.

- It runs its own tools. Both smelt's permissions and its own apply. `bash` runs outside
  smelt's sandbox, so it needs full access.
- Its questions and plans open in smelt's dialogs, its background commands are in `/ps`
  and its subagents in `/subagents`. They keep running when you cancel a turn.
- It loads its own hooks, plugins, skills, MCP servers and `CLAUDE.md`. Only use it in
  projects you trust.

To replace one of its tools with yours, name it in `claude_code.replaces`:

```lua
smelt.tools.register({
  name = "project_shell",
  -- description, parameters, execute ...
  claude_code = { replaces = { "Bash" } },
})
```

`claude_code = { enabled = false }` hides a tool of yours from Claude Code.

## ACP agents

Run any [Agent Client Protocol](https://agentclientprotocol.com) agent, such as Google's
Antigravity, in smelt's interface. It keeps its own tools, models and login.

```lua
smelt.provider.register("antigravity", {
  type = "acp",
  command = "agy",
  args = { "acp" },
})
```

Sign in once with `agy`. Start with the model `antigravity/default`. The others are in
`/model` after the first session.

When the agent asks for permission, smelt's [permissions](../reference/permissions.md)
decide. It can also use smelt's tools, if it accepts MCP servers over HTTP.

To use smelt inside an editor instead, see [Editors](../guide/editors.md).

## Helper models

smelt uses a small model for small tasks. Pick another one for each:

| Task                            | Default                                                                         |
| ------------------------------- | ------------------------------------------------------------------------------- |
| `title`, `predict`, `web_fetch` | Luna on Codex when available, Haiku on Claude Code, otherwise the session model |
| `compact`, `btw`                | The session model, as both need the whole conversation                          |

```lua
smelt.model.set_preferred("title", "openai/gpt-6-luna")
smelt.model.set_preferred("compact", "anthropic/claude-haiku-5-5")
```

## Per-model options

Give a model as a table to set its options:

```lua
smelt.provider.register("ollama", {
  type = "openai-compatible",
  api_base = "http://localhost:11434/v1",
  models = {
    { name = "qwen4:35b-a3b", temperature = 0.8, top_p = 0.95, top_k = 40 },
    { name = "custom-model", input_cost = 2.0, output_cost = 8.0 },
  },
})
```

| Field                                                              | Description                                                                                                                       |
| ------------------------------------------------------------------ | --------------------------------------------------------------------------------------------------------------------------------- |
| `name`                                                             | Model id as sent to the API                                                                                                       |
| `temperature`, `top_p`, `top_k`                                    | Sampling                                                                                                                          |
| `min_p`, `repeat_penalty`                                          | Sampling (`openai-compatible` only). smelt sends `repeat_penalty` as `repetition_penalty`.                                        |
| `extra_body`                                                       | [Request fields](#extra-request-fields) that override provider defaults.                                                          |
| `max_tokens`                                                       | Maximum output tokens. Defaults to the model's limit, or 4096 if unknown.                                                         |
| `context_window`                                                   | Context size in tokens. Overrides provider metadata.                                                                              |
| `tool_calling`                                                     | `false` disables tools for this model                                                                                             |
| `input_cost`, `output_cost`, `cache_read_cost`, `cache_write_cost` | USD per 1M tokens                                                                                                                 |
| `supports_reasoning`                                               | Whether the model takes reasoning parameters. Overrides provider metadata.                                                        |
| `supported_reasoning_efforts`                                      | Reasoning levels offered by `/reasoning` and `Ctrl+T`                                                                             |
| `default_reasoning_effort`                                         | Level used when a selection is unsupported. Must be in `supported_reasoning_efforts`.                                             |
| `thinking_token_budget`                                            | Per-response reasoning token limit for compatible Chat Completions endpoints                                                      |
| `thinking_budgets`                                                 | Per-level budgets for budget-based thinking, e.g. `{ low = 2048, medium = 8192, high = 16384, max = 16384 }`                      |
| `chat_template_kwargs`                                             | Chat-template options forwarded to OpenAI-compatible servers, e.g. `{ enable_thinking = true }`. Independent of reasoning effort. |
| `supports_fast_mode`                                               | Enables `/fast` for this model                                                                                                    |
| `input_modalities`                                                 | Accepted inputs, e.g. `{ "text", "image", "pdf" }`                                                                                |

### Extra request fields

For `openai-compatible` providers, add top-level request fields to a provider
or model with `extra_body = { parallel_tool_calls = false, seed = 42 }`.
Keep secrets out of `extra_body` because requests can appear in logs.

Model values override provider defaults. Objects merge recursively, arrays
replace, and `smelt.json.null` removes an inherited field. Explicit model
settings and runtime overrides take precedence over `extra_body`.
For servers that expect `repeat_penalty` instead of `repetition_penalty`,
set `extra_body = { repeat_penalty = 1.1 }`.

### Tsubasa

Set `TSUBASA_API_KEY` in your environment and register the provider in `init.lua`:

```lua
smelt.provider.register("tsubasa", {
  type = "openai-compatible",
  api_base = "https://api.tsubasa.sh/v1",
  api_key_env = "TSUBASA_API_KEY",
  models = {
    {
      name = "tsubasa-fast", context_window = 32768, max_tokens = 8192,
      tool_calling = false, supports_reasoning = false, input_modalities = { "text" },
    },
    {
      name = "tsubasa-pro", context_window = 32768, max_tokens = 16384,
      tool_calling = false, supports_reasoning = false, input_modalities = { "text" },
    },
  },
})
```

Run `smelt --model tsubasa/tsubasa-fast`, or select `tsubasa/tsubasa-pro` for Pro.
This text-chat configuration sends prompts and your API key to `api.tsubasa.sh`
through the existing Chat Completions transport. It disables tools, reasoning
parameters and non-text inputs. Instructions, loaded skills and conversation
history must share the 32,768-token context with the requested output; reduce
`max_tokens` or loaded context when needed. See the [Tsubasa API documentation](https://tsubasa.sh/docs).

### Custom reasoning models

If your server does not say that a model can reason, list the levels it accepts:

```lua
smelt.provider.register("box", {
  type = "openai-compatible",
  api_base = "http://localhost:8080/v1",
  models = {
    {
      name = "Qwen4-35B-A3B",
      supports_reasoning = true,
      supported_reasoning_efforts = { "off", "low", "high", "xhigh" },
      default_reasoning_effort = "xhigh",
    },
  },
})
```

`/reasoning off` turns reasoning off. `/thinking off` only hides it.

### Costs

smelt knows the prices of popular models, and `/stats` shows the total. For other models,
set the `*_cost` fields, or they count as free. Subscriptions show no cost.
