---
title: "Themes and keymaps"
description: "Over thirty bundled smelt themes, file icons and custom keymaps for the terminal coding agent, set from init.lua."
---

# Themes and keymaps

## Themes

Over thirty themes ship with smelt, and each one recolors the interface and the
syntax highlighting together. Your terminal keeps its own background.

<figure class="term" style="--cols: 80; --rows: 24" data-scheme="dark" data-replay="../../assets/replays/themes-dark.json" aria-label="An answer recolored by one bundled dark theme after another" markdown="0"><pre class="term__screen" aria-hidden="true"></pre></figure>
<figure class="term" style="--cols: 80; --rows: 24" data-scheme="light" data-replay="../../assets/replays/themes-light.json" aria-label="An answer recolored by one bundled light theme after another" markdown="0"><pre class="term__screen" aria-hidden="true"></pre></figure>

Use `/theme <name>` to preview a bundled theme for the session and `/color` to
change the session's slug color. To keep a theme, set it in `init.lua`:

```lua
smelt.theme.apply("catppuccin-mocha")
```

`/theme` lists every bundled name, marked ☾ for dark and ☀ for light. For
themes that restyle more than colors, see the [plugin gallery](../gallery/index.md).

### Your own colors

To change the accent color, add this to `init.lua`:

```lua
smelt.theme.set("SmeltAccent", { fg = 208 })
```

Use the same API for any highlight group, such as `Comment`. See
[shared styles and colors](../extend/ui.md#shared-styles-and-spans) for accepted
color formats.

Or write a full colorscheme at
`~/.config/smelt/lua/smelt/colorschemes/mytheme.lua`:

```lua
return {
  name = "mytheme",
  groups = {
    SmeltAccent  = { fg = 208 },
    SmeltProcess = { fg = 117 },
    SmeltUserBg  = { bg = { dark = 236, light = 254 } },
    Comment      = { fg = 244 },
  },
}
```

and load it from `init.lua`:

```lua
smelt.theme.apply("mytheme")
```

A colorscheme is a table with a required `groups` map and optional `name`,
`syntax` and `light` fields. Groups accept style tables or links to other group
names. Colorschemes also accept `{ dark = ..., light = ... }` color pairs. See
[`ThemeSpec`](../reference/api/types.md#smeltthemethemespec) for the full schema.

The bundled `runtime/lua/smelt/colorschemes/default.lua` is a worked example, and
`runtime/lua/smelt/colorschemes/_groups.lua` lists every group with its role and
description.

To start from a bundled colorscheme instead, `smelt.theme.spec` returns a copy of
it to change and apply:

```lua
local spec = smelt.theme.spec("dracula")
spec.groups.Normal = { fg = { 230, 230, 240 }, bg = { 20, 10, 30 } }
smelt.theme.apply(spec)
```

`theme.apply` takes a colorscheme name or a spec. Specs are isolated copies, so
changes do not mutate the source theme. `smelt.theme.current()` tells what
shows: its `name`, whether it is `light`, and its `syntax` theme.

Declare theme changes at the top level of `init.lua` or a plugin, not in a
`ready` handler. Each reload starts from the default theme and runs your config
again, so removing a line reverts its change.

`/theme` and `/color` pick a theme and tint for the session only. They show over
your config theme until you quit, across reloads. From Lua, read them with
`smelt.theme.session()` and set them with
`smelt.theme.set_session({ theme = name, tint = color })`. A field left out
clears it. `set_session` is an effect, like the other functions the
[API reference](../reference/api/index.md) marks *Effect*: call it from a
command, keymap or event handler. It raises at the top level of a config file.

## File icons

With a [Nerd Font](https://www.nerdfonts.com/) in your terminal, smelt can show a
file-type icon before every path in the conversation that points at a real file:

```lua
smelt.settings.file_icons = true
```

<figure class="term" style="--cols: 110; --rows: 11" data-replay="../../assets/replays/prompt.json" aria-label="File icons before paths in an answer" markdown="0"><pre class="term__screen" aria-hidden="true"></pre></figure>

Icons are colored like nvim-web-devicons; set `smelt.settings.file_icon_colors = false`
for plain icons. Without a Nerd Font the icons show as empty boxes, which is why
this is off by default. To combine icons with vim keys, see
[Recipes](recipes.md#use-vim-keys-and-file-icons).

## Keymaps

Bind keys with `smelt.keymap.set(mode, chord, handler)`. Modes are `"n"`, `"i"`,
`"v"` or `""` (all modes).

```lua
smelt.keymap.set("n", "<C-s>", function()
  smelt.cmd.run("fork")
  smelt.notify.info("session forked")
end)
```

Returning `false` from a handler lets the key fall through to the next binding.

Dialogs and overlays have their own keymap scopes, such as `resume`, `diff` or
`dialog.view`. Pass `opts.scope` to rebind one of their actions, and
`smelt.keymap.unset` to drop a default key:

```lua
smelt.keymap.set("n", "x", "close", { scope = "dialog.view" })
smelt.keymap.unset("", "<M-d>", { scope = "resume" })
```

[Keybindings](../reference/keybindings.md#dialogs-and-overlays) lists every
scope with its actions and default keys.
Built-in chords are listed in [Keybindings](../reference/keybindings.md); for
per-window bindings and richer UI, see [Extend smelt](../extend/index.md).
