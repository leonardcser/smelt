---
title: "AGENTS.md, skills and MCP servers"
description: "Shape what the smelt coding agent knows and can reach: AGENTS.md instructions, skills and MCP servers, with little or no Lua."
---

# Instructions, skills and MCP

What the agent always knows, what it looks up when needed, and the servers it can use.

## Instructions

Write conventions, commands and anything else the agent should always know in Markdown:

| File                        | Applies to                                                                     |
| --------------------------- | ------------------------------------------------------------------------------ |
| `AGENTS.md`                 | The project. smelt reads the one in the current directory or nearest above it. |
| `AGENTS.local.md`           | The project, on your machine. Put it next to `AGENTS.md` and ignore it in Git. |
| `~/.config/smelt/AGENTS.md` | Every project                                                                  |

A Git worktree without its own `AGENTS.local.md` uses the one of the main checkout.

## Skills

A skill is a set of instructions the agent loads only when a task needs it. It is a
directory with a `SKILL.md`, and any files that go with it:

```tree
skills/
  frontend-design/
    SKILL.md
    reference/
      examples.html
```

```markdown
---
name: frontend-design
description: Create production-grade frontend interfaces
---

## Instructions

Detailed instructions for the agent...
```

smelt looks in these places. For the same name, the last one wins:

1. `~/.config/smelt/skills/*/SKILL.md`
2. `~/.claude/skills/*/SKILL.md`
3. `~/.agents/skills/*/SKILL.md`
4. `.smelt/skills/*/SKILL.md`
5. `.claude/skills/*/SKILL.md`
6. `.agents/skills/*/SKILL.md`

`/skills` shows what is loaded, and from where.

## MCP servers

Give the agent the tools of any [Model Context Protocol](https://modelcontextprotocol.io)
server, such as one for Postgres or Slack:

```lua
smelt.mcp.register("filesystem", {
  description = "Read and write files under /tmp via MCP.",
  command = { "npx", "-y", "@modelcontextprotocol/server-filesystem", "/tmp" },
  env = { DEBUG = "true" },
  timeout_ms = 30000,
})
```

For a server on the web, set its `url` instead of a command. Keep tokens out of the file:

```lua
smelt.mcp.register("github", {
  url = "https://api.githubcopilot.com/mcp/",
  headers = { Authorization = "Bearer " .. (os.getenv("GITHUB_TOKEN") or "") },
})
```

smelt speaks Streamable HTTP, not the older SSE transport. It has no browser sign-in, so a
server that needs an account must accept a token.

| Field         | Description                                                     |
| ------------- | --------------------------------------------------------------- |
| `description` | Summary shown by `/mcp`                                         |
| `command`     | Executable, as a string or an argv array                        |
| `args`        | Extra arguments appended to `command`                           |
| `env`         | Environment variables for the server process                    |
| `url`         | Address of a server on the web                                  |
| `headers`     | HTTP headers sent with every request to `url`                   |
| `timeout_ms`  | Connect and tool-call timeout in milliseconds (default `30000`) |
| `enabled`     | Set `false` to skip connecting on startup (default `true`)      |

`/mcp` shows the servers and their tools, which are named `server_tool`, such as
`filesystem_read_file`. A tool the server marks as read-only runs without asking. Any
other asks, unless you [change the policy](../reference/permissions.md#customize-the-policy).
A tool whose input schema no model accepts is skipped, and `/mcp` says why.

The model also gets the instructions a server sends about its tools, so only add servers you
trust. If a server failed to connect, `/reload` tries again.
