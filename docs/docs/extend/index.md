---
title: "Write smelt plugins in Lua"
description: "Extend the smelt coding agent with plain Lua files: slash commands, events, tools, dialogs, overlays and transcript rendering, with no build step."
---

# Plugins

A plugin is a Lua file. It uses the same [Lua API](../reference/api/index.md) as
smelt's own plugins and needs no manifest or build step. To start from a working one, copy
it from the [gallery](../gallery/index.md) or read the [bundled plugins](bundled-plugins.md).

!!! warning "Plugins are trusted code"

    Plugins run with your privileges, outside the sandbox. Read a plugin or a
    project's `.smelt/` config before you trust it.

## Your first plugin

Put a Lua file in `~/.config/smelt/lua/`. It runs when smelt loads it, so register
your commands, keys and tools at the top level:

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

The count is kept when you edit the file, because it lives in
[`smelt.state`](lifecycle.md#keep-state). Command and event names are global, so
pick distinctive ones.

## Load plugins

Only `init.lua` runs on its own. Plugins load in the order you require them, and
deleting the line turns one off. [Bundled plugins](bundled-plugins.md) work the
same way:

```lua
require("smelt.plugins.which_key") -- bundled opt-in plugin
require("hello")                   -- ~/.config/smelt/lua/hello.lua
```

A plugin with several files is a folder with an `init.lua`. `require("review")`
loads `lua/review/init.lua`, which can require its other files by name:

```tree
~/.config/smelt/lua/review/
  init.lua    requires `review.ui` and `review.git`
  ui.lua
  git.lua
```

A trusted project's `.smelt/init.lua` loads modules from `.smelt/lua/`.

To use a plugin from its own repository, clone it into
`~/.config/smelt/packages/<name>/` and require it:

```bash
git clone https://example.com/greeter.git ~/.config/smelt/packages/greeter
```

```lua
-- ~/.config/smelt/init.lua; loads packages/greeter/lua/greeter/init.lua
require("greeter").setup({ name = "smelt" })
```

## Editor setup

smelt keeps a read-only copy of its Lua code, with types for every API, in
`~/.local/share/smelt/builtins/lua/` (`%LOCALAPPDATA%\smelt\data\builtins\lua\`
on Windows). Point Lua Language Server at it for completions and checks:

```json
{
  "runtime.version": "Lua 5.4",
  "workspace.library": ["/home/you/.local/share/smelt/builtins/lua"],
  "diagnostics.globals": ["smelt"]
}
```

In a source checkout, use `runtime/lua` as the library path.

## Run without a terminal UI

Your config also runs in [headless mode](../guide/headless.md). Most of the API works
there, such as `smelt.fs`, `smelt.process`, `smelt.events` and `smelt.tools`. What
draws on screen, such as `smelt.win` and `smelt.dialog`, raises an error. The
[reference](../reference/api/index.md) marks it **UI only**.

Keep the logic apart from the interface, and one plugin works in both.

## Next steps

<div class="grid cards" markdown>

-   :lucide-command: **[Commands and events](commands-and-events.md)**

    Add commands, react to events, bind keys.

-   :lucide-wrench: **[Tools and provider hooks](tools-and-agent.md)**

    Give the agent new tools, change its answers.

-   :lucide-timer: **[Tasks and I/O](async.md)**

    Wait, run processes, watch files.

-   :lucide-refresh-cw: **[Reload and state](lifecycle.md)**

    What a reload keeps, and what it starts over.

</div>

### User interface

<div class="grid cards" markdown>

-   :lucide-list: **[Dialogs and pickers](dialogs.md)**

    Ask questions and let users pick.

-   :lucide-app-window: **[Windows and layouts](ui.md)**

    Overlays, splits, text editors and styles.

-   :lucide-layout-dashboard: **[Built-in views](views.md)**

    Add panels and rearrange what smelt shows.

-   :lucide-panels-top-left: **[Bars and prompt layout](bars.md)**

    Change statuslines, prompt bars and jump pills.

-   :lucide-list-tree: **[Transcript rendering](transcript.md)**

    Change how tools and blocks look.

-   :lucide-paintbrush: **[Paint and screen effects](paint.md)**

    Draw cells and animate the screen.

-   :lucide-text-cursor-input: **[Completions and suggestions](completions.md)**

    Complete paths and suggest text in the prompt.

</div>
