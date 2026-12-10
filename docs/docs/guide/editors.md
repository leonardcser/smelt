---
title: "Editors (ACP)"
description: "Run smelt as the agent of an editor such as Zed through the Agent Client Protocol: setup, sessions, modes and approvals."
---

# Editors (ACP)

`smelt --acp` speaks the [Agent Client Protocol](https://agentclientprotocol.com)
on stdin and stdout, so editors and other ACP clients can run smelt as their
agent. The editor shows the conversation, tool calls and approval prompts;
smelt does the work with your config, providers and tools.

## Zed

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

## Other clients

Any ACP client works the same way: have it run `smelt --acp` in the project
directory. Add flags to pick the model, mode or config, as on the command line:

```bash
smelt --acp --model openai/gpt-5.5 --mode write
```

## How it works

- **One project per process.** smelt serves the directory it starts in. A
  session for another directory is rejected.
- **Sessions.** Sessions are saved like terminal ones, so the editor can list
  them and load one back with its history. `--ephemeral` saves nothing.
  Sessions started in an editor can be resumed in the terminal with
  `smelt --resume`, and the other way round.
- **Modes.** The editor's mode picker lists smelt's modes. `--mode` sets the
  starting one.
- **Approvals.** Calls the [mode](../reference/permissions.md#modes) would ask
  about show up in the editor. Always allow lets that tool run without asking
  for the rest of the session.
- **Config.** Your `init.lua` runs, with the same plugins as
  [headless mode](headless.md#configuration). smelt signs in with its own
  providers, so the editor needs no login.

MCP servers the editor offers are not used. Configure them in smelt instead.
