---
title: "Custom keymaps"
description: "Rebind smelt's keys, bind a key to your own Lua function, change what an action does and define key chords."
---

# Keymaps

Change any key in [`init.lua`](index.md#your-config). [Keybindings](../reference/keybindings.md)
lists the default keys, and the actions and scopes you can use here.

## Rebind a key

Bind a key to an action or to a function of yours. Your keys win over the defaults:

```lua
-- Steer with Alt+Enter instead of Ctrl+Q.
smelt.keymap.set("i", "<M-CR>", "steer", { scope = "prompt" })
smelt.keymap.unset("i", "<C-q>", { scope = "prompt" })

-- Close every read-only dialog with x as well as q.
smelt.keymap.set("n", "x", "close", { scope = "dialog.view" })

-- Run any Lua. Return false to let the key do what it did before.
smelt.keymap.set("n", "S", function() smelt.cmd.run("stats") end, { scope = "diff" })
```

- The first argument is the mode: `"i"` insert, `"n"` normal, `"v"` visual or `""` for all three.
  Without vim, text inputs are in insert mode and everything else in normal mode.
- `"t"` is for keys you press while typing into a [program](../extend/ui.md#programs-in-windows).
- The **scope** is the part of the UI where the key works, such as `diff`. Without one, it
  works everywhere no scope uses it.
- smelt warns when it loads your config if a key runs an action its scope does not have.
  The key then keeps its default.
- A scope can inherit the keys of another. Every list has the keys of `list`, and every
  picker those of `list.nav`.

[`mode_keybinds.lua`](https://github.com/leonardcser/smelt/blob/main/docs/lua-examples/mode_keybinds.lua)
is a longer example.

## Change an action

[`on_action`](../reference/api/keymap.md#smeltkeymapon_action) changes what all keys of an
action do. Here, `Enter` on an empty prompt restores the stash. When the function returns
`false`, the default runs.

```lua
smelt.keymap.on_action("prompt", "submit", function()
  return smelt.prompt.is_empty() and smelt.prompt.unstash()
end)
```

## Key chords

A binding can be several keys, pressed one after another, such as `<leader>x`, `<C-x><C-e>`
or `<Esc>x`. See [`esc_chord.lua`](https://github.com/leonardcser/smelt/blob/main/runtime/lua/smelt/plugins/esc_chord.lua)
for the built-in `Esc Esc`.

To see the possible next keys while you type one:

```lua
require("smelt.plugins.which_key")
```

## Keep drafts stashed

A draft you put aside with `Ctrl+S` comes back once you send a message. To bring it back only
with `Ctrl+S`:

```lua
require("smelt.plugins.auto_unstash"):remove()
```
