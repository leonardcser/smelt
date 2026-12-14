# Compatibility debt

Compatibility code we intend to remove while smelt is alpha is marked with
`COMPAT(<id>)` and documented here.

## `plugins-dir`

`init.lua` is the only Lua entry point of a config directory and of `.smelt/`.
Earlier versions also ran every `plugins/*.lua` on their own. When a
`plugins/` folder still holds Lua files, smelt warns that they no longer load
and points to `lua/` and `require`.

Remove the warning once users have had a few releases to move their plugins.
