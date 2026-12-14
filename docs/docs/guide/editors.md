---
title: "Agent Client Protocol (ACP)"
description: "Run smelt in any ACP client that can launch an agent over stdio. Configure the client and share sessions with the terminal."
---

# Agent Client Protocol (ACP)

Set your [ACP client](https://agentclientprotocol.com/get-started/clients)
to launch `smelt --acp` over stdio in your project directory. Start a separate
process for each project.

To choose a model, mode or config, add [CLI flags](../reference/cli.md):

```bash
smelt --acp --model openai/gpt-5.5 --mode write
```

## Example: Zed

Add smelt to `agent_servers` in Zed's `settings.json`:

```json
{
  "agent_servers": {
    "smelt": {
      "type": "custom",
      "command": "smelt",
      "args": ["--acp"]
    }
  }
}
```

Then start a new thread with smelt from the agent panel.

## How it works

- **Sessions:** resume with `smelt --resume` in the terminal or from your
  client's session list, if available. Add `--ephemeral` to skip saving.
- **Modes:** set the starting [mode](../reference/permissions.md#modes) with
  `--mode` or switch modes in clients with a mode picker.
- **Approvals:** the client asks before a tool runs if the mode requires it.
  **Always allow** applies to that tool for the rest of the session.
- **Config:** smelt uses your provider logins, `init.lua` and the same plugins
  as [headless mode](headless.md#configuration).
- **MCP servers:** configure them in smelt, not in the client.

Want to run another agent inside smelt? See [ACP agents](../customize/providers.md#acp-agents).
