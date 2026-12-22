---
name: customize
description:
  Customize smelt: settings, themes, transcript detail, keybindings, providers,
  MCP, permissions, slash commands, tools, plugins and skills.
---

# Customizing smelt

Persist changes in the active config. Use runtime commands for session-only requests.

```sh
config="${XDG_CONFIG_HOME:-$HOME/.config}/smelt"
builtins="${XDG_DATA_HOME:-$HOME/.local/share}/smelt/builtins"
```

Respect `--config`. For project changes use the repository's `.smelt/` instead.
Read before editing: `init.lua` for Lua, `commands/` for Markdown commands,
`skills/<name>/SKILL.md` for skills.

Search the read-only `$builtins/` with `rg` or `grep`. Read only matching
sections to verify names, signatures and accepted values:

- `docs/customize/` - settings, recipes and config layout
- `docs/extend/` - plugins, UI, events and tools
- `docs/reference/` - permissions, keybindings, commands and CLI
- `docs/reference/api/index.md` - Lua namespaces linking to API pages
- `lua/smelt/` - working examples and `_meta/` type stubs

After edits, call `smelt_reload` once at turn end. Project Lua and Markdown
command changes invalidate trust. They won't load until the user reviews them,
runs `/trust` and reloads. Never grant trust for them.
