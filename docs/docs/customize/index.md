---
title: "Configure smelt with Lua"
description: "Configure the smelt coding agent in Lua: your init.lua, project config, reloading and load order."
---

# Customize

smelt is configured in Lua. Start with `init.lua`, and reach for the other files
only when you need them.

!!! tip "Just ask the agent"

    The built-in `customize` skill knows the config files and the whole Lua API.
    Say what you want, such as "make the accent color orange" or "add a
    /standup command", and the agent edits your `init.lua` and reloads it.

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

Everything starts in `init.lua`, in the config directory: `~/.config/smelt` on
Linux and macOS, `%APPDATA%\smelt` on Windows (`$XDG_CONFIG_HOME` overrides it).
It is plain Lua evaluated at startup, so one file can set options, register
providers and MCP servers, customize the permission policy, add commands, keymaps
and tools.

```lua
-- ~/.config/smelt/init.lua
smelt.settings.vim = true
smelt.settings.defaults = { mode = "plan" }
```

If no config exists on first launch, the setup wizard writes a starter one. To
write a plugin, see [Extend](../extend/index.md).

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

| Flag              | What loads |
| ----------------- | ---------- |
| `--config <dir>`  | That directory in place of `~/.config/smelt`, with all of the files above. Use it for separate profiles. |
| `--config <file>` | Only that Lua file. No `early.lua`, `lua/`, commands, skills or `AGENTS.md` from a config directory. |
| `--clean`         | No user config and no project `.smelt/` config: only the built-ins. |

`--lua <code>` runs a Lua snippet after all config, so it wins over every
file. Repeat it to run several:

```sh
smelt --lua 'smelt.settings.vim = false'
smelt --clean --lua 'require("smelt.plugins.goal")'
```

A restart keeps all of these flags.

## Project config

Put repo-specific keymaps, commands, permission policy or MCP servers in
`.smelt/` inside the project. A fresh clone then carries the project's
conventions with it.

Because this is code that runs on your machine, smelt only loads `.smelt/` after
you trust it. Review the files, then run `/trust` from the project. Editing
`.smelt/early.lua`, `init.lua`, `lua/**/*.lua`, `commands/*.md` or `runtime/**/*.lua`
invalidates the trust until you run `/trust` again. A reload while the project
is not trusted skips all of `.smelt/`: its commands and keymaps go away and its
settings revert. Run `/trust` first, then reload. From Lua, use
`smelt.trust.status()` and `smelt.trust.mark()`.

## Reloading

Saved Lua config reloads automatically. To reload by hand, run `/reload` or
press `F5`. If a turn is running, the reload waits until the agent is idle.
When the agent is idle, an open dialog closes first. Several requests make one
reload.

A reload runs the bundled runtime, your config and a trusted project's config
again, in a fresh Lua state. Each reload starts from the defaults, so a keymap,
setting or theme line you delete goes back to its default.

A reload is all or nothing: if a file fails, the old config stays active and
the error stays on screen until a reload succeeds. It also shows in
`/messages`.

If your config fails at launch, smelt runs only the bundled runtime, without
your `early.lua` or the providers your config declares, and shows the error
until a reload succeeds. Fix the file, then save it or run `/reload`. The
config's handlers for the launch `ready` event and `smelt.cli.on_command`
handlers never run in that session, even after the fix. If your config loads but cannot satisfy a
command-line option, such as `--model` naming a model it does not declare,
smelt drops the command-line options for the session and shows why.

Automatic reloads cover only Lua. `/reload` also re-reads `AGENTS.md`, skills,
MCP server declarations and `--system-prompt` files. To stop the file watcher,
set `smelt.settings.auto_reload = false`.

A reload keeps the conversation as it is. But every request starts with the
tools and the system prompt. If a reload changes either, the next request
misses the provider's prompt cache, and later requests hit it again.

## Load order

smelt loads these files in order. Every file is optional.

| Order | File                              | Purpose |
| ----- | --------------------------------- | ------- |
| 1     | `early.lua`                       | Declare CLI flags or disable bundled modules. See [Early config](#early-config). |
| 2     | `.smelt/early.lua`                | Project-scoped early config. Requires trust. |
| 3     | Bundled modules                   | Built-in modes, commands, tools and plugins. |
| 4     | `init.lua`                        | Main config, and the modules it requires. |
| 5     | `.smelt/init.lua`                 | Project config, so it can change anything above. Requires trust. It can require modules from `.smelt/lua/`. |
| 6     | `--lua` snippets                  | Command-line overrides, in order. |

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
