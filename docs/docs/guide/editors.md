---
title: "Use smelt in your editor (ACP)"
description: "Run smelt in any ACP client that can launch an agent over stdio. Configure the client and share sessions with the terminal."
---

# Editors

Use smelt inside any editor or app that speaks the
[Agent Client Protocol](https://agentclientprotocol.com/get-started/clients) (ACP). Set
it to run `smelt --acp` in your project, with any [flags](../reference/cli.md#flags) you
like:

```bash
smelt --acp --model openai/gpt-6.2-sol --mode write
```

## Zed

Add smelt to `settings.json`, then start a new thread with it from the agent panel:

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

## What to expect

- **Sessions** are shared with the terminal, so `smelt --resume` finds them.
- **Modes** come from `--mode`, or from the editor's mode picker.
- **Approvals** show in the editor. **Always allow** lasts for the session.
- **Config** is your `init.lua`, except for what needs the terminal UI.
- **MCP servers** are set up in smelt, not in the editor.

To run another agent inside smelt, see [ACP agents](../customize/providers.md#acp-agents).
