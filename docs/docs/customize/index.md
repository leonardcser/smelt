---
title: "Configure smelt with Lua"
description: "Configure the smelt coding agent in Lua: your init.lua, project config, reloading and load order."
---

# Configure

smelt is configured in Lua. Edit `init.lua` to change settings, providers, themes and keys.
Changes apply when you save.

## Your config

- **Linux and macOS:** `~/.config/smelt/init.lua`
- **Windows:** `%APPDATA%\smelt\init.lua`

```lua
-- ~/.config/smelt/init.lua
smelt.settings.vim = true
smelt.theme.apply("catppuccin-mocha")
```

!!! tip "Just ask smelt"

    Say what you want changed. The built-in `customize` skill knows how.

Split a larger config into files in `lua/`, and load them with `require`:

```tree
~/.config/smelt/
  early.lua      runs before the command line is read (optional)
  init.lua       your config
  lua/           modules: `require("statusline")` loads `lua/statusline.lua`
  commands/      markdown slash commands
  skills/        skills
  AGENTS.md      instructions for every session
```

### Other configs

| Flag              | Description                                                                                              |
| ----------------- | -------------------------------------------------------------------------------------------------------- |
| `--config <dir>`  | That directory in place of `~/.config/smelt`, with all of the files above. Use it for separate profiles. |
| `--config <file>` | Only that Lua file. No `early.lua`, `lua/`, commands, skills or `AGENTS.md` from a config directory.     |
| `--clean`         | No user config and no project `.smelt/` config: only the built-ins.                                      |

`--lua <code>` runs Lua after all config, so it wins over every file:

```bash
smelt --lua 'smelt.settings.vim = false'
smelt --clean --lua 'require("smelt.plugins.goal")'
```

## Project config

Put settings, commands and keymaps for one repository in `.smelt/` at its root. It can hold
`early.lua`, `init.lua`, `lua/`, `commands/` and `runtime/`. See the
[recipe](recipes.md#set-rules-for-one-repository).

This is code that runs as you, outside the sandbox. So smelt only loads it after you read it
and run `/trust` there. Any change needs `/trust` again.

## Reloading

- **Lua** reloads when you save. What you see changes at once. What the agent uses, such as tools,
  hooks and permissions, changes when the running turn ends. Turn that off with
  `smelt.settings.auto_reload = false`.
- **Everything else**, such as `AGENTS.md`, skills and MCP servers, reloads with `/reload`
  or `F5`.
- **During a turn**, `/reload now` reloads before the agent's next step instead. A running tool
  finishes with the old code.
- **Every open session** reloads with `/reload all`.

The conversation stays. If a file has an error, the last working config stays too, and
`/messages` shows the error. See
[Troubleshooting](../guide/troubleshooting.md#config-changes-do-not-load).

## Load order

Every file is optional. Later ones win.

| Order | File               | Description                                                                                                 |
| ----- | ------------------ | ----------------------------------------------------------------------------------------------------------- |
| 1     | `early.lua`        | Declare CLI flags or disable bundled modules. See [Early config](#early-config).                            |
| 2     | `.smelt/early.lua` | Project-scoped early config. Requires trust.                                                                |
| 3     | Bundled modules    | Built-in modes, commands, tools and plugins.                                                                |
| 4     | `init.lua`         | Main config, and the modules it requires.                                                                   |
| 5     | `.smelt/init.lua`  | Project config, so it can change anything above. Requires trust. It can require modules from `.smelt/lua/`. |
| 6     | `--lua` snippets   | Command-line overrides, in order.                                                                           |

## Early config

Only `early.lua` can add your own CLI flags, or stop bundled tools and plugins from
loading:

```lua
-- ~/.config/smelt/early.lua
smelt.cli.register_flag({ name = "ci", kind = "boolean" })
smelt.builtins.disable({ tools = { "web_fetch" } })
```

```lua
-- ~/.config/smelt/init.lua
if smelt.cli.get("ci") then
  smelt.settings.autoupgrade = "off"
end
```

It can only use `smelt.cli`, `smelt.builtins`, `smelt.provider` and `smelt.phase`.

## Next steps

<div class="grid cards" markdown>

-   :lucide-settings: **[Settings](settings.md)**

    Every setting you can put in `init.lua`.

-   :lucide-cpu: **[Providers and models](providers.md)**

    Local models, API keys, Claude Code and ACP agents.

-   :lucide-palette: **[Themes and icons](appearance.md)**

    Bundled themes, your own colors and file icons.

-   :lucide-command: **[Keymaps](keymaps.md)**

    Rebind keys and add your own.

-   :lucide-square-slash: **[Custom commands](commands.md)**

    Slash commands from a Markdown file.

-   :lucide-sparkles: **[Instructions, skills and MCP](agent.md)**

    `AGENTS.md`, skills and MCP servers.

-   :lucide-book-open: **[Recipes](recipes.md)**

    Ready setups to copy.

-   :lucide-blocks: **[Plugins](../extend/index.md)**

    New tools, commands and views in Lua.

</div>
