---
title: "Themes and icons"
description: "Over thirty bundled smelt themes, your own colors and file icons for the terminal coding agent, set from init.lua."
---

# Themes and icons

## Themes

More than thirty themes come with smelt. Each one colors the interface and the code.

<figure class="term" style="--cols: 80; --rows: 24" data-scheme="dark" data-replay="../../assets/replays/themes-dark.json" aria-label="An answer recolored by one bundled dark theme after another" markdown="0"><pre class="term__screen" aria-hidden="true"></pre></figure>
<figure class="term" style="--cols: 80; --rows: 24" data-scheme="light" data-replay="../../assets/replays/themes-light.json" aria-label="An answer recolored by one bundled light theme after another" markdown="0"><pre class="term__screen" aria-hidden="true"></pre></figure>

Use `/theme <name>` to preview a bundled theme for the session and `/color` to
change the session's slug color. To keep a theme, ask smelt to make it your default
or set it in `init.lua`:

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

Any other highlight group works the same way, such as `Comment`. See
[Styles](../extend/ui.md#styles) for the color formats.

For a full theme, write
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

Then use it with `smelt.theme.apply("mytheme")`. See
[`ThemeSpec`](../reference/api/theme.md#smeltthemethemespec) for every field, and
[`_groups.lua`](https://github.com/leonardcser/smelt/blob/main/runtime/lua/smelt/colorschemes/_groups.lua)
for every group.

To change a bundled theme, start from a copy of it:

```lua
local spec = smelt.theme.spec("dracula")
spec.groups.Normal = { fg = { 230, 230, 240 }, bg = { 20, 10, 30 } }
smelt.theme.apply(spec)
```

Change themes at the top level of `init.lua` or a plugin, not in a `ready` handler, so
that removing the line and reloading brings the old one back.

### Themes for one session

`/theme` and `/color` last until you quit, over the theme of your config. In a command, key
or event handler, `set_session` does the same:

```lua
smelt.theme.set_session({ theme = "dracula", tint = 208 })
```

Choose what `/color` changes with `tint_groups`:

```lua
smelt.extend("theme.tint_groups", "my.tint", function(_, color)
  return { SmeltSeparator = { fg = color }, SmeltStatusBg = { fg = color } }
end)
```

For full control, see
[`smelt.theme.set_layer`](../reference/api/theme.md#smeltthemeset_layer).

## File icons

With a [Nerd Font](https://www.nerdfonts.com/), smelt can show an icon before every path in
the conversation:

```lua
smelt.settings.file_icons = true
```

<figure class="term" style="--cols: 110; --rows: 11" data-replay="../../assets/replays/prompt.json" aria-label="File icons before paths in an answer" markdown="0"><pre class="term__screen" aria-hidden="true"></pre></figure>

For icons without colors, set `smelt.settings.file_icon_colors = false`.
