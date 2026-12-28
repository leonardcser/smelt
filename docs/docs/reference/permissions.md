---
title: "Permissions"
description: "How smelt decides what the coding agent may do without asking: access levels, modes, path rules, session approvals and the OS sandbox."
---

# Permissions

Every tool call needs an **access level**. Each
[mode](../guide/prompts.md#choose-how-much-the-agent-may-do) runs calls up to its own
level, and asks or denies above it. [Path rules](#path-rules) say where calls may go,
and the [sandbox](#the-sandbox) holds commands to it.

## Access levels

| Access  | Allows                                                        |
| ------- | ------------------------------------------------------------- |
| `read`  | Reads                                                         |
| `write` | Writes in the workspace, and commands in the write sandbox.   |
| `full`  | Writes anywhere, and commands without a sandbox               |

The **workspace** is the project root and, in a Git repository, its worktrees and Git
directory. A symlink cannot lead out of it.

## Modes

| Mode    | Runs without asking | Above that | `bash` runs in                            |
| ------- | ------------------- | ---------- | ----------------------------------------- |
| `plan`  | `read`              | denied     | the read sandbox                          |
| `read`  | `read`              | asks       | the read sandbox                          |
| `write` | `read`, `write`     | asks       | the write sandbox                         |
| `yolo`  | everything          | never asks | no sandbox, unless a `"deny"` rule exists |

In [headless mode](../guide/headless.md#permissions) nobody can answer, so what would ask is
denied.

To add your own mode:

```lua
smelt.mode.register({
  name = "review",
  access = "read",   -- "read" (default), "write" or "full"
  above = "deny",    -- "ask" (default) or "deny"
  after = "read",
})
```

## Path rules

A path rule applies the same way in every mode:

| Rule      | Read         | Write                 |
| --------- | ------------ | --------------------- |
| `"allow"` | runs         | needs `write`         |
| `"read"`  | runs         | needs `full`          |
| no rule   | runs         | needs `full`          |
| `"ask"`   | needs `full` | needs `full`          |
| `"deny"`  | never        | never, even at `full` |

Use `"read"` to open one file in an `"ask"` directory, or to protect one in the
workspace. In yolo mode only `"deny"` has an effect.

```lua
-- every mode
smelt.permissions.paths({
  ["~/dev/other"] = "allow",   -- a second project
  ["~/.aws"]      = "ask",
  ["**/.env"]     = false,     -- remove a default
})

-- these modes only
smelt.permissions.paths({ ["~/.ssh"] = "deny" }, { modes = { "yolo" } })

smelt.permissions.rule("~/.ssh/id_ed25519", "yolo")   --> "deny"
```

Each call adds to the existing rules. Relative paths start at the project, and `*`, `?`
and `**` work (`**/x` matches anywhere). The rule for the closest folder wins, so
`["~/.ssh/known_hosts"] = "read"` works inside `["~/.ssh"] = "ask"`. At the same depth,
a rule for the mode wins, then the longer pattern.

### Default rules

| Rule      | Paths                                                                                                                                                                                                                                                                                                          |
| --------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `"allow"` | The workspace, temp directories, saved plans and build caches: XDG cache, Cargo, rustup, Go, npm, bun, pnpm, Yarn, Gradle, Maven                                                                                                                                                                               |
| `"read"`  | `~/.ssh/known_hosts` and `~/.ssh/config`                                                                                                                                                                                                                                                                       |
| `"ask"`   | Credentials: `~/.ssh`, `~/.gnupg`, `~/.password-store`, `~/.aws`, `~/.azure`, gcloud, `gh`, `~/.kube`, `~/.git-credentials`, `~/.netrc`, Cargo and PyPI tokens, `~/Library/Keychains`, the logins of Claude Code, Codex and smelt, and `.env` files (except `.env.example`, `.env.sample` and `.env.template`) |

You cannot change the rule for smelt's own logins, in `auth/` of the
[state directory](storage.md).

### SSH-signed commits in write mode

Git can sign through your SSH agent, without reading the key file:

1. Check that `ssh-add -l` lists your signing key.
2. Give Git the text of the **public** key. Use `--global` for all repositories:

   ```bash
   git config --local user.signingkey "key::$(cat ~/.ssh/id_ed25519.pub)"
   ```

3. Start smelt from the same terminal, so it gets `SSH_AUTH_SOCK`. The socket must not
   be under `~/.ssh`.

If SSH needs the public key file to pick an identity, add
`["~/.ssh/id_ed25519.pub"] = "read"` to your path rules.

## The permission prompt

The dialog shows the call, with a diff for edits. It warns about commands without a
sandbox and writes outside the project. While you type or use another view, it waits
and smelt shows `waiting for you`.

| Option                              | Effect                                                    |
| ----------------------------------- | --------------------------------------------------------- |
| **allow once**                      | Run this call.                                            |
| **deny**                            | Block this call (`Esc`).                                  |
| **allow `<tool>` for this session** | Run this tool up to this call's access.                   |
| **allow `<path>` for this session** | Run calls beneath this path up to this call's access.     |

The path is the one of the `"ask"` rule, or else the file's directory. Approvals last
until `/new` or exit.

Press `Tab` to add a note for the model. Typing selects **deny**: to send the note with
an approval, press `Esc` and choose an allow option.

To manage session approvals from Lua:

```lua
smelt.permissions.allow({ tool = "bash" }, "write")           -- approve bash up to write
smelt.permissions.allowed({ tool = "bash" }, "read")          -- true: write covers read
smelt.permissions.allow({ path = "~/dev/other" }, "full")     -- approve a directory
smelt.permissions.allowed({ path = "~/dev/other/a" }, "read") -- true: beneath it
smelt.permissions.clear()                                     -- forget every approval
```

## The sandbox

Commands run in a sandbox of the operating system: bubblewrap (`bwrap`) on Linux and
Seatbelt on macOS. It has the mode's access, unless the model asks for more. So Read
mode can run `git log` or a linter without asking, and a build asks for `write` first.

A command in the sandbox:

- can write the temp directories and, at `write`, the workspace, `"allow"` paths and
  directories you approved;
- cannot read `"ask"` and `"deny"` paths. Rules with `*` cover the files in the project
  when the command starts, except in folders Git ignores or when the project is your
  home directory;
- does not get smelt's API keys. Other variables stay.

Without a sandbox, every `bash` call needs `full`: it asks outside yolo mode, and cannot
run while a `"deny"` rule exists. That is the case on Windows, on Linux without `bwrap`
or user namespaces, and inside another macOS sandbox. `smelt.sandbox.status()` tells
which.

!!! warning "A convenience, not a security boundary"

    The sandbox stops mistakes, not a determined model. A command can still use the
    network and the SSH agent, or have another process (`systemd-run`, tmux, Docker)
    run something. Claude Code's own `Bash`, MCP servers and language servers run
    outside it. For untrusted prompts, models, repos or MCP servers, run smelt in a
    container or VM.

## Customize the policy

`smelt.permissions.check(call)` decides every call that touches no `"deny"` path, and
returns `"allow"`, `"ask"` or `"deny"`. Extend it in `init.lua`:

```lua
smelt.extend("permissions.check", "my.policy", function(next, call)
  if call.tool == "web_fetch" and call.args.url:find("example.com", 1, true) then
    return "deny"
  end
  if call.origin == "claude-code" and call.native_tool == "WebSearch" then
    return "ask"
  end
  return next(call)
end)
```

| Field            | Description                                                                           |
| ---------------- | ------------------------------------------------------------------------------------- |
| `tool`, `args`   | The tool and its arguments. Claude Code's `Bash` counts as `bash`.                    |
| `access`, `mode` | The access it needs, and the current mode                                             |
| `paths`          | `{ path, intent, access }` for each path it reads or changes                          |
| `origin`         | Who runs it: `"smelt"`, `"mcp"`, `"claude-code"` or `"acp"`                           |
| `native_tool`    | The agent's own name for it, such as `"Bash"` in Claude Code or `"execute"` over ACP  |

For shell commands, use [`smelt.shell.parse`](api/shell.md#smeltshellparse) instead of
matching the text. It returns `nil` for anything but plain commands. This allows a line such
as `grep -r TODO src | head -5` only if every command in it is on a list:

```lua
local allowed = { cat = true, grep = true, head = true, ls = true, wc = true }

smelt.extend("permissions.check", "my.commands", function(next, call)
  local commands = call.tool == "bash" and smelt.shell.parse(call.args.command)
  if not commands then return next(call) end
  for _, argv in ipairs(commands) do
    if not allowed[argv[1]] then return next(call) end
  end
  return "allow"
end)
```

## Access of each tool

| Built-in tools                                                             | Access                                |
| -------------------------------------------------------------------------- | ------------------------------------- |
| `read_file`, `glob`, `grep`, `show_image`                                  | `read`, `full` for an `"ask"` path    |
| `web_fetch`, `web_search`, `load_skill`, `ask_user_question`               | `read`                                |
| `edit_file`, `write_file`, `edit_notebook`, `switch_cwd`, `enter_worktree` | `write`, `full` outside the workspace |
| `stop_process`, `smelt_reload`                                             | `write`                               |
| `bash`                                                                     | The mode's, or what the model asks    |

- MCP tools are `read` when the server marks them `readOnlyHint`, or else `full`.
- Claude Code's tools count as the smelt tool they match, such as `Write` as
  `write_file`. `Bash` is `full`. Others are `read` if they only touch its own session,
  such as `ToolSearch`, or else `full`.
- Your own tools [say what they touch](../extend/tools-and-agent.md#say-what-a-tool-may-touch).
