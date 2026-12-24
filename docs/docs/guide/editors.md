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

- **Sessions** are the same as in the terminal. An editor can open one that a terminal shows, and
  `smelt --resume` one that the editor shows. Both follow along, and either can send the next message.
- **Closing the editor** while the agent works lets it finish first, like
  [closing a terminal](sessions.md#keep-a-session-running).
- **Modes** come from `--mode`, or from the editor's mode picker.
- **Approvals** show in the editor and in every terminal that shows the session. The first answer
  counts. **Always allow** lasts for the session.
- **Questions** with choices show in the editor too. For anything else, the editor tells you to
  answer in a terminal.
- **Config** is your `init.lua`, except for what needs the terminal UI.
- **MCP servers** are set up in smelt, not in the editor.

This needs Linux or macOS.

To run another agent inside smelt, see [ACP agents](../customize/providers.md#acp-agents).
