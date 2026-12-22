---
title: "Configure smelt with Lua"
description: "Configure the smelt coding agent in Lua: your init.lua, project config, reloading and load order."
---

# Configure

Edit [`init.lua`](#your-config) to change settings, providers and keybindings.
Changes reload on save.

<div class="grid cards" markdown>

-   :lucide-book-open: **[Recipes](recipes.md)**

    Ready setups for a local model, an API key, vim keys and more.

-   :lucide-cpu: **[Providers and models](providers.md)**

    Register providers, choose models and reasoning.

-   :lucide-settings: **[Settings](settings.md)**

    Every setting you can put in `init.lua`.

-   :lucide-palette: **[Themes and keymaps](appearance.md)**

    Bundled themes, your own colors, file icons and keys.

-   :lucide-square-slash: **[Custom commands](commands.md)**

    Slash commands in Markdown or Lua.

-   :lucide-sparkles: **[Skills, MCP and instructions](agent.md)**

    `AGENTS.md`, skills and MCP servers.

</div>

## Your config

- **Linux and macOS:** `~/.config/smelt/init.lua`
- **Windows:** `%APPDATA%\smelt\init.lua`

If set, `$XDG_CONFIG_HOME` overrides the default config directory.
The setup wizard creates `init.lua` if it doesn't exist.

```lua
-- ~/.config/smelt/init.lua
smelt.settings.vim = true
smelt.settings.defaults.mode = "write"
smelt.settings.remember.mode = false
```

Or ask smelt for the change in a session, such as "turn on vim keys" or "show less
of each turn". The built-in `customize` skill edits these files for you. To add
tools or respond to events, see [Plugins](../extend/index.md).

`init.lua` is the only file that runs on its own. Put larger pieces of config in
`lua/` and load them with `require`:

```
~/.config/smelt/
  early.lua      optional: runs before the command line is parsed
  init.lua       your config
  lua/           modules: require("statusline") loads lua/statusline.lua
  commands/      markdown slash commands
  skills/        skills
  AGENTS.md      instructions for every session
```

### Other configs

Three flags change which config a session loads:

| Flag              | What loads                                                                                               |
| ----------------- | -------------------------------------------------------------------------------------------------------- |
| `--config <dir>`  | That directory in place of `~/.config/smelt`, with all of the files above. Use it for separate profiles. |
| `--config <file>` | Only that Lua file. No `early.lua`, `lua/`, commands, skills or `AGENTS.md` from a config directory.     |
| `--clean`         | No user config and no project `.smelt/` config: only the built-ins.                                      |

`--lua <code>` runs a Lua snippet after all config, so it wins over every
file. Repeat it to run several:

```sh
smelt --lua 'smelt.settings.vim = false'
smelt --clean --lua 'require("smelt.plugins.goal")'
```

A restart keeps all of these flags.

## Project config

Put shared settings, commands and keymaps in `.smelt/` at the repository root.
Project config runs as code with your privileges. Review it before running
`/trust` in the project.

Changes to project Lua files or Markdown commands invalidate trust. The next
reload skips the project config until you review the changes and run `/trust`
again. See [Set rules for one repository](recipes.md#set-rules-for-one-repository).

## Reloading

- **Lua:** Save the file. If a turn is running, changes apply when it ends.
  Set `smelt.settings.auto_reload = false` to disable automatic reloads.
- **Other files:** Run `/reload` or press `F5` to also reload `AGENTS.md`,
  skills, MCP server declarations and `--system-prompt` files.

Reloading preserves the conversation. Removing an override restores the
underlying setting. Changing tools or the system prompt can cause a prompt
cache miss on the next request.

If a reload fails, the previous config stays active. At startup, smelt falls
back to built-in defaults. Check `/messages`, fix the file and reload.
Restart to reapply startup flags and hooks. See [Troubleshooting](../guide/troubleshooting.md#config-changes-do-not-load).

## Load order

smelt loads these files in order. Every file is optional.

| Order | File               | Purpose                                                                                                     |
| ----- | ------------------ | ----------------------------------------------------------------------------------------------------------- |
| 1     | `early.lua`        | Declare CLI flags or disable bundled modules. See [Early config](#early-config).                            |
| 2     | `.smelt/early.lua` | Project-scoped early config. Requires trust.                                                                |
| 3     | Bundled modules    | Built-in modes, commands, tools and plugins.                                                                |
| 4     | `init.lua`         | Main config, and the modules it requires.                                                                   |
| 5     | `.smelt/init.lua`  | Project config, so it can change anything above. Requires trust. It can require modules from `.smelt/lua/`. |
| 6     | `--lua` snippets   | Command-line overrides, in order.                                                                           |

## Early config

`early.lua` runs before the command line is parsed. It is the only place to add
your own CLI flags or to stop bundled tools and plugins from loading:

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

Only `smelt.cli`, `smelt.builtins`, `smelt.provider` and `smelt.phase` are
available in early config.
