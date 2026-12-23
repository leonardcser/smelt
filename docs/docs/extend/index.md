---
title: "Write smelt plugins in Lua"
description: "Extend the smelt coding agent with plain Lua files: slash commands, events, tools, dialogs, overlays and transcript rendering, with no build step."
---

# Plugins

Plugins are Lua files that use the same [Lua API](../reference/api/index.md)
as smelt's built-in plugins. No manifest or build step required.
See the [gallery](../gallery/index.md) for working examples.

!!! warning "Plugins are trusted code"

    Plugins run with your user's privileges and are not sandboxed. Review
    third-party plugins and project `.smelt/` config before you trust them.

<div class="grid cards" markdown>

-   :lucide-command: **[Commands and events](commands-and-events.md)**

    Add commands, react to events, bind keys.

-   :lucide-app-window: **[Windows and dialogs](ui.md)**

    Compose windows, dialogs and pickers.

-   :lucide-panels-top-left: **[Bars and prompt layout](bars.md)**

    Change statuslines, prompt bars and jump pills.

-   :lucide-list-tree: **[Transcript rendering](transcript.md)**

    Change how tools and blocks look.

-   :lucide-paintbrush: **[Paint and screen effects](paint.md)**

    Draw cells and animate screen effects.

-   :lucide-wrench: **[Tools and provider hooks](tools-and-agent.md)**

    Add agent tools and provider hooks.

-   :lucide-timer: **[Tasks and I/O](async.md)**

    Wait, run processes, watch files.

-   :lucide-blocks: **[Bundled plugins](bundled-plugins.md)**

    Working plugins that ship with smelt.

</div>

Signatures and types are in the [API reference](../reference/api/index.md). The
[gallery](../gallery/index.md) has small plugins recorded in action.

## Anatomy of a plugin

A plugin is a Lua module in `~/.config/smelt/lua/`. Top-level statements run
when it loads, so that is where you register behavior.

```lua
-- ~/.config/smelt/lua/hello.lua
local state = smelt.state.get("hello")

state.greetings = state.greetings or 0
smelt.cmd.register("hello", function(ctx)
  state.greetings = state.greetings + 1
  local name = ctx.args[1] or "world"
  smelt.notify.info("hello, " .. name)
end, { description = "greet someone" })
```

Load it from `init.lua`, and `/hello` is available as soon as you save:

```lua
-- ~/.config/smelt/init.lua
require("hello")
```

<figure class="term term--keys" style="--cols: 110; --rows: 30" data-replay="../assets/replays/plugin.json" aria-label="Running the /hello command from the plugin" markdown="0"><pre class="term__screen" aria-hidden="true"></pre></figure>

`smelt.state.get(name)` returns a table that survives `/reload`, so the count
carries over when you edit the file. Command, keymap and event names are
global, so pick distinctive ones.

`init.lua` is the only file that runs on its own, so the order plugins load in
is the order you require them. To turn one off, delete its line. Bundled
plugins load the same way:

```lua
require("smelt.plugins.which_key") -- bundled opt-in plugin
require("hello")                   -- ~/.config/smelt/lua/hello.lua
```

A plugin with several files is a folder with an `init.lua`. `require("review")`
loads `lua/review/init.lua`, which can require its other files by name:

```
~/.config/smelt/lua/review/
  init.lua    require("review.ui"), require("review.git")
  ui.lua
  git.lua
```

A trusted project's `.smelt/init.lua` requires modules from `.smelt/lua/` the
same way.

### Packages

A plugin can ship as its own repository with a `lua/` directory. Clone it into
`~/.config/smelt/packages/<name>/` and its modules load with `require`, after
your own `~/.config/smelt/lua/`. Packages do nothing until you `require` them,
typically from `init.lua`:

```sh
git clone https://example.com/greeter.git ~/.config/smelt/packages/greeter
```

```lua
-- ~/.config/smelt/init.lua; loads packages/greeter/lua/greeter/init.lua
require("greeter").setup({ name = "smelt" })
```

## Editor setup

smelt mirrors its Lua runtime, including type stubs for every API, to
`~/.local/share/smelt/builtins/lua/` (`%LOCALAPPDATA%\smelt\data\builtins\lua\`
on Windows). Point Lua Language Server at it for completions and diagnostics.
Treat the folder as read-only; upgrades replace it.

```json
{
  "runtime.version": "Lua 5.4",
  "workspace.library": ["/home/you/.local/share/smelt/builtins/lua"],
  "diagnostics.globals": ["smelt"]
}
```

In a source checkout, use `runtime/lua` as the library path.

## Host and UiHost

Every API belongs to one of two tiers, shown on its reference page.

- **Host** works everywhere, including `smelt --headless`: `smelt.fs`,
  `smelt.http`, `smelt.process`, `smelt.events`, `smelt.tools`, and so on.
- **UiHost** needs the terminal UI and raises in headless mode: `smelt.win`,
  `smelt.buf`, `smelt.dialog`, `smelt.overlay`, `smelt.prompt`, and so on. A few
  modules, such as `smelt.theme` and `smelt.notify`, mix both: each reference
  entry states which tier it needs.

Keep core logic on Host APIs and presentation on UiHost APIs, and the same plugin
works in the TUI and in CI.

## Hot reload

See [Reloading](../customize/index.md#reloading) for triggers and error handling.

Launch, `/reload` and a cwd change each load a new Lua generation: all Lua
config runs again in a fresh Lua state. The new generation loads first as a
candidate. Its module bodies run while external effects are held back, and APIs
with live effects raise `<api> is unavailable while loading a Lua candidate`.
Only when it loads without error does it replace the running one.

So a module body declares: commands, keymaps, tools, settings, theme, windows,
signals and hooks. Effects belong in `ready` and `unload` handlers, commands,
keymaps and other callbacks. The [API reference](../reference/api/index.md)
marks each function that raises in a module body with *Effect*. When a generation ends,
its commands, keymaps, hooks, timers, tasks, subscriptions and windows end with
it. Module-local variables start fresh, and so do signals: each starts from
the initial value the new generation declares.

UI resources keep their view across a reload only when created with an
explicit `name`, such as `smelt.buf.new({ name = ... })`,
`smelt.win.new(buf, { name = ... })` or `smelt.overlay.new({ name = ... })`.
The new generation's declaration with the same name gets back the same
resource, with its scroll, cursor, size and position. Its options are replaced:
options left out go back to their defaults. Unnamed resources are new in each
generation, and the old ones close. To restore a plugin's UI:

1. Keep handles such as windows and timers in module locals, and only plain
   flags, such as whether a panel is open, in `smelt.state.get(name)`.
2. Re-open the UI from the module body when that state says it was open.
3. Name each resource so the reopened one keeps its view.

```lua
local state = smelt.state.get("my_plugin")

local function open()
  local buf = smelt.buf.new({ name = "my_plugin.buf" })
  local win = smelt.win.new(buf, { name = "my_plugin.win", surface = "readonly_text" })
  smelt.overlay.new({ name = "my_plugin.overlay", layout = smelt.ui.leaf(win) })
  state.is_open = true
end

if state.is_open then open() end
```

### Ready and unload

Two built-in events mark the edges of a generation. Subscribe with
`smelt.events.on` in a module body; each generation subscribes its own
handlers.

| Event    | When it fires                                                                                                                                                                                                                                                                                                                                                                       |
| -------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `ready`  | After every launch, reload or cwd change, once layout is current. `ctx.kind` is `"launch"`, `"reload"` or `"cwd"`.                                                                                                                                                                                                                                                                  |
| `unload` | Once when the generation ends. On reload or cwd change it fires after the replacement loads without error, just before it takes over (`ctx.kind` is `"reload"` or `"cwd"`). A failed replacement leaves it unfired. At exit it fires after the TUI closes (`ctx.kind` is `"exit"`), and `ctx.reason` is `"quit"`, `"restart"` or `"terminated"`. `print` then reaches the terminal. |

```lua
smelt.events.on("ready", function(ctx)
  if ctx.kind == "launch" then smelt.notify.info("hello") end
end)
```

Both run their handlers synchronously, so handlers cannot yield. Use `unload`
to release what smelt cannot dispose itself, such as processes or files your
plugin started. Tasks and timers an `unload` handler starts never run, and its
`smelt.state` writes do not reach the next generation; its
`smelt.state.persistent` writes do.

## Plugin state

`smelt.state.get(name)` returns a table that survives `/reload` but not a
restart. Use it for UI state and caches.

```lua
local s = smelt.state.get("my_plugin")
s.counter = (s.counter or 0) + 1
```

It carries plain data only: `nil`, booleans, numbers, strings, and tables of
them with string, number or boolean keys, each table stored in one place.
Functions, userdata such as windows and timers, tables with metatables, and a
table stored twice or inside itself stay behind. The reload warns with each key
path, such as `smelt.state.get("panel").timer is a userdata`. Every slot
carries over, whether or not the new generation reads it.

`smelt.state.persistent(name)` returns a store that survives restarts and that
every running smelt shares. It is a JSON file in the state directory (see
[Storage and environment](../reference/storage.md)).

```lua
local recent = smelt.state.persistent("recent_files")

local function opened(path)
  recent:set("last", path)
  recent:update("history", function(history)
    history = history or {}
    table.insert(history, path)
    return history
  end)
end

smelt.cmd.register("last-file", function()
  smelt.notify.info(recent:get("last") or "no file yet")
end)
```

- `get(key)` and `all()` read what any session last wrote. They return copies,
  so changing a returned table stores nothing.
- `set(key, value)` stores one key and leaves the others alone. `nil` removes it.
- `update(key, fn)` changes a value based on the current one. No write from
  another session is lost: if the key changed meanwhile, `fn` runs again on the
  new value. Keep `fn` free of side effects.
- `on_change(key, fn)` calls `fn(value)` each time any session changes the key,
  this one included. Use it to tell every open session something. The returned
  handle's `:remove()` ends it.

Writes are on disk when they return, and raise in a module body: make them from
a handler, such as `ready`. Reads open the file each time, so on hot paths such
as paints use a value you already hold. Values that must change together
belong in one key.

## String-literal aliases

Parameters typed `smelt.<namespace>.<Name>` accept a closed set of strings, and
your editor autocompletes and checks them. Use the canonical name:
`smelt.vim.set_mode("normal")` works, `"n"` does not. Open aliases such as
[`smelt.signal.Name`](../reference/api/types.md#smeltsignalname) accept any string
and list well-known names as hints.
