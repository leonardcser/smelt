---
name: customize
description:
  Customize smelt. Change theme/colors, rebind keys, add slash commands,
  register tools/plugins, toggle settings, write skills. Includes a Lua
  capability map and pointers to exact signatures in the on-disk built-ins.
---

# Customizing smelt

Smelt is configured in Lua. Anything the user asks you to tweak (colors,
keybinds, slash commands, settings, tools, plugins, skills) happens by editing
Lua files under the user's config directory and reloading the runtime.

This skill gives you:

1. The core principle for how to respond
2. Where customization files live
3. Concrete recipes for the common asks
4. A compact Lua capability map with pointers to exact generated signatures

## Core principle: persist the change, don't punt to slash commands

When the user asks to change something, **edit the config file so the change
survives a restart**. Do not answer with "use a slash command" for durable
customization. Slash commands are runtime actions a user runs themselves; they
don't update `init.lua`, so preference changes are lost on the next launch.

Your default workflow is:

1. **Read** the user's `~/.config/smelt/init.lua` (create it if missing).
2. **Edit** in the specific Lua call that effects the change (e.g.
   `smelt.theme.set("SmeltAccent", { fg = 208 })`). Preserve every
   existing line.
3. **Call `smelt_reload`** so the edit takes effect now without waiting for the
   user to restart smelt.
4. Briefly tell the user what changed and where.

Mention runtime slash commands only for explicitly session-scoped choices such
as `/color`.

## When to use this skill

Load it whenever the user asks to persistently modify how smelt itself behaves:

- "change the prompt color to X" / "switch theme to <color>" / "make accents
  <color>"
- "rebind <chord> to <action>" / "add a shortcut for X"
- "add a /command that does X"
- "set <setting> to X" / "turn on vim mode" / "disable thinking blocks"
- "add an MCP server" / "register a provider" / "use OpenRouter"
- "register a tool that <does X>"
- "write a plugin that <does X>"
- "write a skill that <does X>"

Do **not** load this skill for ordinary coding work in the user's project. Only
load it when the target of the change is _smelt's own config_.

## Where things live

### User-editable

Smelt reads Lua from these locations, later sources overriding earlier:

| Path                                                   | Purpose                                  |
| ------------------------------------------------------ | ---------------------------------------- |
| Embedded in the binary                                 | Built-in plugins, commands, colorschemes |
| `$XDG_CONFIG_HOME/smelt/` (default `~/.config/smelt/`) | Global user config                       |
| `<cwd>/.smelt/`                                        | Project-local config (gated by `/trust`) |

Inside each user dir, the layout is:

```
~/.config/smelt/
  early.lua                -- optional: CLI flags and builtins.disable, before argv parses
  init.lua                 -- runs at startup: the only entry point
  lua/                     -- require() modules, incl. smelt/colorschemes/<name>.lua
  packages/<name>/lua/     -- require() modules of a cloned plugin repo (user dir only)
  commands/<name>.md       -- markdown /commands
  skills/<name>/SKILL.md   -- skills
  AGENTS.md                -- extra system-prompt content
```

Only `early.lua` and `init.lua` run on their own. Put a plugin in
`lua/<name>.lua` (or `lua/<name>/init.lua` with more files beside it) and add
`require("<name>")` to `init.lua`. A project's `.smelt/init.lua` requires from
`.smelt/lua/` the same way.

A session started with `--config <dir>` uses that directory instead;
`--config <file>` or `--clean` load no config directory. Ask the user before
assuming the default path when they mention one of these flags.

Use `~/.config/smelt/` for changes that should apply everywhere. Use `./.smelt/`
for changes that should only apply in the current project (run `/trust` once
after creating it).

Project instructions live outside `.smelt/`: the nearest `AGENTS.md`, plus an
`AGENTS.local.md` next to it for instructions only for this machine (keep it out
of git). Linked worktrees without their own `AGENTS.local.md` read the main
worktree's.

### Read-only built-in source (for reference)

On every launch, smelt mirrors its embedded `runtime/lua/smelt/` tree to:

```
$XDG_DATA_HOME/smelt/builtins/lua/smelt/
```

Default: `~/.local/share/smelt/builtins/lua/smelt/`. The mirror is
version-stamped, so an upgrade refreshes it. **Treat this directory as
read-only**: edits there are wiped on the next launch after a smelt upgrade. Use
it for reading examples. Write changes to `~/.config/smelt/` (or `./.smelt/`).

What's inside that's useful when authoring custom Lua:

| Path under `builtins/lua/smelt/` | What it gives you                                                          |
| -------------------------------- | -------------------------------------------------------------------------- |
| `_meta/<module>.lua`             | LuaCATS type stubs. Best place to look up exact signatures + field shapes. |
| `_meta/_types.lua`               | Every class / alias used in `_meta/*.lua` (e.g. `smelt.theme.ThemeSpec`).  |
| `commands/<name>.lua`            | Worked `smelt.cmd.register` examples (e.g. `docs.lua`).                    |
| `colorschemes/<name>.lua`        | Worked `ThemeSpec` tables. `default.lua` is the canonical reference.       |
| `plugins/<name>.lua`             | Bundled plugin patterns (e.g. background commands, plan mode).             |
| `completers/<name>.lua`          | Built-in completer patterns.                                               |
| `dialogs/<name>.lua`             | Built-in dialog patterns.                                                  |

Reach for these before writing new Lua: copy the closest worked example, then
adapt.

### Reference docs

For deep details on a specific function (parameter shapes, return tables, opts
records), read the LuaCATS type stubs under the builtins mirror:

```
$XDG_DATA_HOME/smelt/builtins/lua/smelt/_meta/
```

One file per namespace (`cmd.lua`, `keymap.lua`, `theme.lua`, etc.) plus
`_types.lua` for shared classes/aliases referenced by signatures. The stubs use
LuaCATS syntax (`---@class`, `---@field`, `---@type fun(...)`), which is dense
but precise. The capability map further down helps locate the relevant namespace.

### Finding the config + builtins dirs from a shell

```bash
# config dir (where init.lua lives):
echo "${XDG_CONFIG_HOME:-$HOME/.config}/smelt"

# builtins dir (read-only worked examples):
echo "${XDG_DATA_HOME:-$HOME/.local/share}/smelt/builtins/lua/smelt"
```

If `init.lua` doesn't exist, create the directory and the file. The first-launch
wizard does this normally, but you may be invoked when neither has happened yet.

## Hot reload

A reload re-runs the built-in Lua, `init.lua` and the modules it requires, a
trusted project's `.smelt/` config and any `--lua` snippets in a fresh Lua state. It loads as a
candidate and replaces the running config only if every file loads without
error; otherwise the old config keeps running and the error stays on screen.
Each reload starts from defaults, so a keymap, setting or theme line you delete
reverts. Module locals and Lua-declared signals start fresh; only plain data in
`smelt.state.get(name)` tables carries over. Declare commands, keymaps, theme
and windows in the module body; put effects in handlers of the `ready` and
`unload` events (`smelt.events.on("ready", fn)`). UI resources keep their view
only when created with an explicit `name`.

**Call `smelt_reload` once, at the end of your turn,** after you edit files
under `~/.config/smelt/` or `./.smelt/`. The reload fires when the turn ends, so
it never cancels its own call. Several calls in one turn make one reload.

A reload that changes a tool or the system prompt makes the next request miss
the prompt cache. Group tool edits into one reload when you can.

Do **not** silently flip `smelt.settings.auto_reload` in the user's config. It is
enabled by default, but if the user disabled it, respect that choice.

For reference (don't recommend these unless the user asks):

| How                   | Triggered by   | When it fires                                                  |
| --------------------- | -------------- | -------------------------------------------------------------- |
| `smelt_reload` tool   | You, the agent | At end of the current turn (the path you should use)           |
| `/reload`             | User typing    | Once the agent is idle; an open dialog closes first            |
| `F5`                  | User keypress  | Once the agent is idle; an open dialog closes first            |
| `auto_reload` setting | User setting   | Lua-file changes, debounced and deferred until the agent is idle |

`auto_reload` re-runs only the Lua config. `smelt_reload`, `/reload` and `F5` also re-read prompt inputs (`AGENTS.md`, `SKILL.md`, `--system-prompt`), and new or removed markdown custom commands need one of them too. Existing markdown custom commands read their file body on each invocation, so body edits do not need reload.

## Recipes

### Rebind a key

`smelt.keymap.set(mode, chord, handler) -> Reg`. Modes are `"n"` (normal), `"i"`
(insert), `"v"` (visual), or `""` (all). Chord syntax follows nvim conventions:
`<C-y>`, `<S-Tab>`, `<leader>x`, etc.

```lua
-- In ~/.config/smelt/init.lua
smelt.keymap.set_leader("<space>")
smelt.keymap.set("n", "<leader>r", function()
  smelt.cmd.run("resume")
end)
```

`<leader>` expands when the binding is registered; existing bindings keep the
leader value they were created with. The default leader is a single backslash
(`\\`).

```lua
-- In ~/.config/smelt/init.lua
smelt.keymap.set("n", "<C-y>", function()
  smelt.transcript.loaded_text_expensive(function(text)
    smelt.clipboard.write(text)
    smelt.notify.info("copied transcript")
  end)
end)
```

Scoped bindings override that scope's defaults. Bind the named prompt actions
so the keys follow custom action handlers too:

```lua
-- In ~/.config/smelt/init.lua
smelt.keymap.set("i", "<C-q>", "submit", { scope = "prompt" })
smelt.keymap.set("i", "<M-CR>", "steer", { scope = "prompt" })
```

To remove a binding programmatically use `smelt.keymap.unset(mode, chord)`. For
permanent removal, just delete the registration line.

`smelt.keymap.list()` returns every currently-bound chord. Useful when the user
asks "what's bound to X?".

### Change a workflow without rebinding keys

`smelt.keymap.on_action(scope, action, handler)` intercepts every key for the
named action in that scope, plus `smelt.keymap.run(action)`. Handlers receive
`{ scope, action, mode }`, newest first. Return `false` to pass to the next
handler or the default. Any other result consumes the action.

For manual stash restore only, put `require("smelt.plugins.auto_unstash"):remove()`
in `init.lua`. Ctrl+S still toggles the draft. `smelt.prompt.stash()`,
`unstash()`, `unqueue()` and `is_empty()` work with attachments. Subscribe to
`smelt.events.on("prompt_submit", handler)` for accepted messages, not commands.
The payload has `kind` (`"send"`, `"turn"` or `"request"`), `empty` and `modal`.

### Change the accent color

Edit `~/.config/smelt/init.lua` and add (or update) a `smelt.theme.set` call for
the relevant highlight group:

```lua
-- In ~/.config/smelt/init.lua
smelt.theme.set("SmeltAccent", { fg = 208, bold = true })
```

`smelt.theme.set(group, style)` overrides one highlight group; the override
persists across reloads because it lives in `init.lua`. Common group names:
`SmeltAccent` (primary accent), `Comment`, `SmeltDiffAddBg`,
`SmeltDiffDeleteBg`, `SmeltSlug` (task-slug pill), `SmeltSeparator` (prompt bars,
borders, and statusline separators). Read
`$XDG_DATA_HOME/smelt/builtins/lua/smelt/colorschemes/_groups.lua` for every
group with its role when the user needs to discover names.

If the user names a session-color preset (`"ember"`, `"coral"`, `"rose"`,
`"gold"`, `"ice"`, `"sky"`, `"blue"`, `"lavender"`, `"lilac"`, `"mint"`,
`"sage"`, `"silver"`), set the relevant highlight group in `init.lua` with
`smelt.theme.set(...)` so the preference survives a restart:

```lua
smelt.theme.set("SmeltAccent", { fg = 208 })
```

The runtime command `/color <preset>` is session-only and exists to distinguish
parallel sessions. Use it only when the user explicitly asks for a
current-session color.

### Write a full colorscheme

Drop a Lua file at `~/.config/smelt/lua/smelt/colorschemes/<name>.lua` that
returns a `ThemeSpec` table:

```lua
return {
  groups = {
    SmeltAccent      = { fg = 208, bold = true },
    Comment          = { fg = 244 },
    SmeltDiffAddBg   = { bg = 22 },
    -- string-valued entries reference another group in this spec:
    SmeltProcess     = "SmeltAccent",
  },
}
```

Then load it: `smelt.theme.apply("<name>")`. Read
`$XDG_DATA_HOME/smelt/builtins/lua/smelt/colorschemes/default.lua` for the
canonical worked example. Light/dark variants share the same file: use
`{ dark = ..., light = ... }` color pairs.

### Add a /command

Write `~/.config/smelt/lua/<name>.lua` and add `require("<name>")` to `init.lua` (or put it inline in `init.lua`):

```lua
smelt.cmd.register("greet", function(arg)
  smelt.notify.info("hello " .. (arg or "world"))
end, {
  desc = "say hello",
  args = "[name]",      -- shown in /command help
  busy = "run",         -- run (default), reject, queue_request, or queue_command
  startup_ok = false,   -- runnable before init is complete (default false)
  hidden = false,       -- hide from completer + help (default false)
})
```

The handler receives the trailing argument string (or `nil`). Errors are
surfaced as in-app notifications.

Worked example: read `$XDG_DATA_HOME/smelt/builtins/lua/smelt/commands/docs.lua`
to see how `/docs` uses `smelt.os.open_url`, `smelt.clipboard.write`, and
`smelt.notify.info` for a graceful clipboard fallback.

### Toggle/set a setting

Write the assignment into `~/.config/smelt/init.lua`. Assigning an unknown key
or wrong type raises at the call site.

```lua
-- In ~/.config/smelt/init.lua
smelt.settings.vim = true
smelt.settings.auto_compact = true
smelt.settings.compact_threshold = 0.65
smelt.settings.show_tps = true
```

The full table of settings (key, type, default, description) is in the
**Settings** section further down; use it to confirm a key exists and is spelled
correctly before writing.

`/settings` and `--set KEY=VALUE` exist as runtime/CLI overrides but do not
persist; always make the change in `init.lua` so it survives a restart.

### Customize the status line and other bars

The statusline is a bar, `smelt.statusline`, and so are `smelt.headerline`
(source `goal`), `smelt.prompt.aux` (the tip row above the prompt, source
`tip`), `smelt.prompt.queue` (queued messages and the stash marker, sources
`queued` and `stash`), `smelt.prompt.top` (the rule with the working
indicator, model, tokens and cost) and `smelt.prompt.bottom`.
Every bar is a `smelt.bar.Bar`; call its methods with `:`. Register a named
source with `bar:add(name, handler)`. The retained renderer calls sources when
signals or explicit invalidation make their output dirty:

```lua
smelt.statusline:add("greeting", function()
  return { { text = "hi", style = { fg = "SmeltAccent" } } }
end)
```

The handler returns an item or a list of them. Each item is
`{ text, style?, priority?, align_right?, truncatable?, separated?, row? }`
(`smelt.bar.Item`); `row = 2` and up make a strip taller. To draw a bar
yourself, use `bar:set_view(function(ctx) ... return measured_layout end)`.
Create fresh leaves inside the factory; the bar owns their resources and
registrations. Names are local to that view. `bar:set_view(nil)` restores sources. Sources can be
`{ render = fn, signals = { "signal_name" } }` to update automatically.
Use `ctx.invalidate_after(ms)` for animation. Built-ins carry their dependencies
when moved. A wrapper calls `source.render(ctx)` and retains `source.signals`.
For state without a signal, call `bar:invalidate()` after changing it. The canonical worked example lives at
`$XDG_DATA_HOME/smelt/builtins/lua/smelt/statusline.lua`. Each built-in segment
is its own source (statusline: `slug`, `vim_mode`, `mode`, `tps`,
`permission`, `keymap`, `procs`, `agents`, `vim_pending`, `notice`, `hints`, `cursor`; prompt
top: `pause`, `indicator`, `elapsed`, `retry`, `model`, `reasoning`, `tokens`, `cost`):
`bar:remove(name)` drops one, `bar:builtin(name)` returns it for wrapping, and
`bar:clear()` drops them all. `smelt.bar.new({ name = ... })` makes a new bar;
place it in a layout with `bar:node()`. The reasoning label has its own source:
`smelt.prompt.top:add("reasoning", smelt.reasoning.source({ animate = false }))`
disables its one-shot selection sweep. `duration_ms`, `width`, `highlight` and
per-effort `styles` customize the effect without replacing model rendering.

### Restyle the bars and the prompt

Every bar takes `bar:configure(config)` (`smelt.bar.Config`):
`layout = "strip" | "rule"`, `bg`, `separator`, `separator_style`, `rule`,
`rule_style`, `fill_selectable` and `visible`. `bar:reset(key)` restores a
constructor default. Any window, `smelt.prompt.win` and each bar's `bar.win`
included, takes `win:configure({ style = group, pad_left = n, pad_right = n,
prefix = ... })`; `style` is a theme group or shared style table, and `prefix` paints
a marker such as `"> "` into the left padding. A filled prompt block:

```lua
local prompt = smelt.prompt
for _, win in ipairs({ prompt.top.win, prompt.win, prompt.bottom.win }) do
  win:configure({ style = "SmeltUserBg" })
end
for _, bar in ipairs({ prompt.top, prompt.bottom }) do
  bar.win:configure({ pad_left = 1, pad_right = 1 })
  bar:configure({ layout = "strip" })
end
```

A one-row prompt: `smelt.prompt.top:configure({ visible = false })` and
`smelt.prompt.bottom:configure({ visible = false })`.
Use `smelt.ui.source("screen.left", "files", factory, { height = "fill" })`
for a draggable sidebar. A factory returns fresh windows or a layout. Wrap
`screen`'s `center`, `body` or `root` with `ctx.next()` to change structure;
those callbacks run on resize. Rearrange borrowed nodes such as `ctx.parts.body`
and `ctx.parts.statusline` in `root`. `smelt.ui.slots()` returns records with
`name`, supported `options`, `structural` and `destination`. `ui.sources(target)`
lists panels or stages and their possible `parts` even before first use.
Use `ui.configure("stats", { placement = "screen.right" })` to move a viewer.
Use `ui.show` for placeable displays and `dialog.new` for required interactions.
`ui.presentation(name)` reads resolved preferences. Declare lazy targets with
`ui.declare("notes", { host = "viewer", panels = { "summary" } })`
or structural parts with `ui.composer("browser", { root = { "list", "preview" } })`.
Rearrange `picker.root` with `ui.source("picker", "root", fn)` and rebind
`picker` or `picker.prompt` actions rather than intercepting window keys.
Use `ui.source("dialog", "frame", fn)` for shared chrome or
`ui.source("files", "root", fn)` to arrange existing `ctx.parts` nodes.
For another status row, set `row = 2` on a bar item.

### Customize jump pills

`smelt.transcript.pills.top` and `.bottom` are bars with a built-in `label`
source. Replace labels with `bar:add("label", function(ctx) ... end)` and styles
with `bar:configure({ style = "SmeltAccent" })`. Sources and view factories read
`ctx.state = { label, target, view }`; a factory's context stays live for its
renderers. Click navigation stays built in; `on_press` can replace it.
`smelt.style.merge(base, patch)` preserves style references and explicit false.
`smelt.style.resolve(style)` returns a snapshot. Top-anchored overlays can use
`reserve = true` to keep navigation targets below their current geometry.

### Pin startup defaults (model / mode / reasoning)

```lua
smelt.settings.defaults = {
  model = "openai/gpt-5.5",
  mode = "plan",
  reasoning_effort = "high",
}
```

CLI flags still win over this. Each field is optional.

### Register a provider

```lua
smelt.provider.register("openai", {
  type = "openai",
  api_base = "https://api.openai.com/v1",
  api_key_env = "OPENAI_API_KEY",
  models = { "gpt-5.5", { name = "gpt-5-mini", temperature = 0.7 } },
})
```

`type` is one of `openai-compatible`, `openai`, `codex`, `anthropic-compatible`,
`anthropic`, `copilot`. Re-registering the same name replaces the previous
entry.

### Register an MCP server

```lua
smelt.mcp.register("filesystem", {
  command = { "npx", "-y", "@modelcontextprotocol/server-filesystem", "/tmp" },
  env = { DEBUG = "true" },
  timeout = 30000,
  enabled = true,
})
```

MCP tool names get prefixed with the server name (`filesystem_read_file`).
They count as `full` access unless the server marks them read-only.

### Register an agent tool

Write `~/.config/smelt/lua/<name>.lua` and add `require("<name>")` to `init.lua` (or put it inline in `init.lua`):

```lua
smelt.tools.register({
  name = "weather",
  description = "Look up the current weather for a city.",
  parameters = {
    type = "object",
    properties = {
      city = { type = "string", description = "City name" },
    },
    required = { "city" },
  },
  execute = function(args, ctx)
    local resp = smelt.http.get("https://wttr.in/" .. args.city .. "?format=3")
    return resp.body
  end,
  summary = function(args) return "weather: " .. args.city end,
  access = "read", -- "read" | "write" | "full", or function(args, mode)
  -- optional: paths, preflight, render, decide, override
})
```

Pass `override = true` to replace a built-in tool with the same name.

### Permissions

Each call has an access level: `read`, `write` (the workspace and `allow`
paths) or `full`. A mode allows calls up to its `access` and asks (or denies,
with `above = "deny"`) above it: `plan` read/deny, `normal` read/ask, `apply`
write/ask, `yolo` full. Path rules say where calls may go, in every mode or
only some; the sandbox follows them:

```lua
smelt.permissions.paths({
  ["~/dev/other"] = "allow", -- like the workspace
  ["~/.aws"] = "ask",        -- reads and writes need full
})
smelt.permissions.paths({ ["~/.ssh"] = "deny" }, { modes = { "yolo" } }) -- never
```

Wrap the policy to customize it:

```lua
local check = smelt.permissions.check
smelt.permissions.check = function(call) -- { tool, origin, native_tool, args, access, mode, paths }
  if call.tool == "bash" and call.args.command:match("^git status") then return "allow" end
  return check(call)
end
```

Read `$XDG_DATA_HOME/smelt/builtins/lua/smelt/permissions.lua` (defaults),
`_meta/permissions.lua` and `_meta/sandbox.lua` for the full API.

Choose what `/files`, `/search` and `@` list, which does not change what may be
read. Pass `{ agent = true }` to `rules` for the agent's `grep` and `glob`:

```lua
smelt.files.rules({ ["*.snap"] = "skip", ["deps/"] = false, [".env"] = "show" })
smelt.files.filter(function(file) return not file.path:find("legacy") end) -- false hides
```

### Write a project-local skill

When the user wants the agent to know something only inside this project:

```
<project>/.smelt/skills/<name>/SKILL.md
```

With frontmatter:

```markdown
---
name: my-skill
description: One-line summary the agent reads to decide whether to load.
---

# Skill body in markdown

Any reference content the agent should consult on demand.
```

Then run `/trust` once after creating `.smelt/`. The agent will see the skill in
its `# Skills` listing and can load it via `load_skill`.

## Bundled plugins

<!-- PLUGINS_BEGIN -->
<!-- This region is auto-generated by `cargo xtask gen-lua-docs`. Do not edit by hand. -->

Bundled with smelt. To add your own, write a module under `~/.config/smelt/lua/` and require it from `init.lua`.

### Autoloaded

Loaded on every launch unless opted out via `smelt.builtins.disable({ plugins = { "<name>" } })` in `early.lua`.

| Plugin | Summary |
| --- | --- |
| `smelt.plugins.auto_continue` | Recover paused turns and apply the configured idle continuation policy. |
| `smelt.plugins.auto_unstash` | Restore a stashed draft after sending or queueing a message. |
| `smelt.plugins.banner` | Empty-state logo decoration + shutdown logo/resume-hint banner. |
| `smelt.plugins.barrelroll` | Barrel roll: `/barrelroll` spins the whole screen one full turn, pulling back as it goes so it spins clear of the edges. |
| `smelt.plugins.block_nav` | Transcript block navigation. |
| `smelt.plugins.compact` | Compacts older history while preserving a live recent suffix. |
| `smelt.plugins.diff` | /diff and `smelt diff`: a Git status, branch review and history viewer. |
| `smelt.plugins.esc_chord` | Esc returns to the prompt or unqueues messages; Esc Esc jumps to the latest output, then cancels or rewinds. |
| `smelt.plugins.file_finder` | /files and /search: find workspace or Git-tracked files by name, or search their contents, with a source preview beside the results. |
| `smelt.plugins.herdr` | Reports smelt's status and resume command to herdr in a herdr pane. |
| `smelt.plugins.image_viewer` | Enter on a show_image block: inspect its saved snapshot full screen. |
| `smelt.plugins.inspector_session` | The inspector's session tab: model, context, tokens, cost, compaction and location. |
| `smelt.plugins.inspector_timing` | The inspector's timing tab: live frame times, and scopes ranked by total time. |
| `smelt.plugins.output_view` | `O` in the transcript: open the full output of the block under the cursor. |
| `smelt.plugins.plan_mode` | The `present_plan` tool and its approval UI. |
| `smelt.plugins.predict` | Input prediction plugin. |
| `smelt.plugins.process_control` | Ctrl-G: stop waiting for a foreground command or agent while it keeps running. |
| `smelt.plugins.scroll_pills` | Clickable scroll-pill overlays navigate the transcript. |
| `smelt.plugins.snake` | /snake (or F11) - snake in a floating window. hjkl or the arrows steer, space starts over, q, Esc or Ctrl-C closes. |
| `smelt.plugins.subagents` | /subagents: watch live transcripts and stop running agents. |
| `smelt.plugins.terminal_title` | Keeps the terminal window/tab title in sync with smelt. |
| `smelt.plugins.title` | Session title plugin. |
| `smelt.plugins.turn_notifications` | Optional terminal desktop notification when an agent turn ends. |
| `smelt.plugins.upgrade` | Upgrade plugin: when to run `smelt upgrade`, and what to show. |
| `smelt.plugins.version` | /version - the running smelt build and whether a newer release is known. |

### Opt-in

Shipped but not autoloaded. Add `require("smelt.plugins.<name>")` to `~/.config/smelt/init.lua` to enable.

| Plugin | Summary |
| --- | --- |
| `smelt.plugins.autocomplete` | Local completion from prompt history, the current draft and recent replies. |
| `smelt.plugins.donut` | /donut - Andy Sloane's donut.c, spinning over everything on screen. |
| `smelt.plugins.glob` | Find files by glob pattern with the glob tool. |
| `smelt.plugins.goal` | Goal lifecycle plugin. |
| `smelt.plugins.grep` | Search file contents with the grep tool. |
| `smelt.plugins.lsp` | Optional LSP tool facade for agent code navigation. |
| `smelt.plugins.notebook` | Optional notebook editing: edit_notebook with cell previews, staleness preflight, and per-path locking. |
| `smelt.plugins.peers` | Discover and message independent live smelt sessions in this repository. |
| `smelt.plugins.plot` | Optional plot tool: line, area, scatter, bar, histogram and heatmap charts drawn as text, sized to the transcript width. |
| `smelt.plugins.show_ansi` | Optional show_ansi tool: shows ANSI-colored text, from a file of program output or hand-written escapes. |
| `smelt.plugins.which_key` | Show possible next keys in a chord, from local to global bindings. |
| `smelt.plugins.workspace` | Let the agent list, attach and detach projects in the current session. |

<!-- PLUGINS_END -->

## Settings

<!-- SETTINGS_BEGIN -->
<!-- This region is auto-generated by `cargo xtask gen-lua-docs`. Do not edit by hand. -->

Read or write via `smelt.settings.<key>` from `init.lua`. Saved Lua config reloads automatically by default; run `/reload` to apply changes manually. Override from the CLI with `--set KEY=VALUE`. Assigning an unknown key or wrong type raises at the call site.

| Key | Type | Default | Description |
| --- | --- | --- | --- |
| `vim` | `boolean` | `false` | Vi keybindings in the prompt. |
| `system_clipboard` | `boolean` | `true` | Sync prompt kills and yanks with the OS clipboard. Disable to keep `C-w`/`C-k`/`C-u`/`C-y` and vim `y`/`p` internal when OSC 52 clipboard writes are unreliable. Bracketed terminal paste still works. |
| `auto_compact` | `boolean` | `true` | Auto-summarize when request context usage crosses `compact_threshold` (forced on in headless). |
| `auto_continue` | `"off"` \| `"goal"` \| `"always"` | `"goal"` | Idle auto-continue policy: `off` disables it, `goal` continues active auto goals, and `always` continues any idle session. Except with `off`, a turn paused by a quota or rate limit resumes on its own. |
| `math_rendering` | `"unicode"` \| `"graphics"` | `"graphics"` | Display math as Unicode text or Kitty graphics (Unicode fallback when unsupported). |
| `kitty_graphics` | `"auto"` \| `"on"` \| `"off"` | `"auto"` | Use Kitty graphics for images and math: `auto` detects terminal support, `on` and `off` force it. |
| `show_tps` | `boolean` | `true` | Tokens/sec in status bar. |
| `show_tokens` | `boolean` | `true` | Context token count in status bar. |
| `show_cost` | `boolean` | `true` | Session cost in status bar. |
| `show_prediction` | `boolean` | `true` | Ghost-text input predictions in the prompt. |
| `show_tips` | `boolean` | `true` | Curated discovery tips in the start banner and prompt chrome. |
| `file_icons` | `boolean` | `false` | Show Nerd Font file-type icons before inline-code paths that point at existing files. |
| `file_icon_colors` | `boolean` | `true` | Color inline-code file icons with nvim-web-devicons colors when `file_icons` is enabled. |
| `show_slug` | `boolean` | `true` | Task-slug label in status bar. |
| `terminal_title` | `boolean` | `true` | Keep the terminal window/tab title in sync with the current session title. |
| `auto_reload` | `boolean` | `true` | Watch the `.lua` files under the config folders (`~/.config/smelt/`, `.smelt/`, runtime overrides) and reload the Lua config when any of them changes. Prompt inputs such as AGENTS.md, SKILL.md, and `--system-prompt` reload only with `/reload`, `F5` or the `smelt_reload` tool. |
| `compact_threshold` | `number` | `0.8` | Fraction of the configured context window (0, 1] at which the bundled compact plugin auto-triggers before oversized requests. |
| `compact_keep_recent_groups` | `number` | `1` | Minimum number of trailing message groups kept verbatim after compaction. A group is a user message, a plain assistant message, or an assistant tool-use step together with its tool outputs. |
| `compact_ahead` | `boolean` | `false` | Learn when to start summarizing in the background. Reduces waiting but may use more tokens. |
| `request_audit` | `"off"` \| `"summary"` \| `"full"` | `"summary"` | Request audit storage mode. `summary` keeps timing, token, cost, and size metadata only; `full` stores reconstructable provider payloads; `off` disables request audit writes. |
| `fast_mode` | `boolean` | `false` | Request the provider's accelerated inference mode when supported. |
| `cache_ttl_long` | `boolean` | `false` | Anthropic prompt cache TTL. `false` uses the 5-minute ephemeral TTL; `true` opts into the 1-hour TTL. Has no effect on non-Anthropic providers. |
| `web_search_provider` | `"auto"` \| `"duckduckgo"` \| `"brave"` | `"auto"` | Search provider used by `web_search`; `auto` prefers Brave when its API key is available and otherwise uses DuckDuckGo. |
| `brave_search_api_key_env` | string | `"BRAVE_SEARCH_API_KEY"` | Environment variable containing the Brave Search API key. |
| `web_fetch_render` | `"http"` \| `"auto"` \| `"browser"` | `"auto"` | JavaScript rendering policy for `web_fetch`: `http` never launches a browser, `auto` renders challenge and SPA-shell responses, and `browser` always renders. |
| `web_fetch_renderer_command` | string | `""` | Renderer executable used by `web_fetch`. It reads a JSON request from stdin and writes rendered HTML, status, and final URL as JSON to stdout. |
| `shell` | string | `""` | Shell that runs the `bash` tool's commands and `smelt.process.spawn_bg`: the program and its leading arguments, separated by spaces, such as `/bin/zsh -fc`. The command is passed as the last argument. Empty uses `sh -c`. |
| `worktree_root` | string | `".worktrees"` | Root directory for managed git worktrees. Relative paths are resolved inside the git root and contain worktrees directly; absolute paths are external roots and get a per-repository bucket. Supports leading `~`, `$VAR`, and `${VAR}` expansion; relative roots may not escape the repo. |
| `autoupgrade` | `"off"` \| `"notify"` \| `"install"` \| `"auto"` | `"auto"` | Autoupgrade behavior. `"off"` skips checks; `"notify"` announces updates for `/upgrade`; `"install"` installs stable releases in the background, and the next launch uses them; `"auto"` also restarts idle sessions into any newly installed version, resuming them. Source builds, the unstable channel, and unwritable install directories only notify. |
| `autoupgrade_channel` | `"stable"` \| `"unstable"` | `"stable"` | Release channel that autoupgrade, `/upgrade`, and `smelt upgrade` without `--channel` use: `"stable"` (published GitHub releases) or `"unstable"` (`main` HEAD). Project config cannot change it. |

<!-- SETTINGS_END -->

## Tier rule: Host vs UiHost

Two tiers exist:

- **Host**: works everywhere, including headless (`smelt -p '...'`).
- **UiHost**: needs the TUI; calling these from a headless run raises.

If you're writing a plugin that might run headless (CI scripts, batch prompts),
avoid UiHost calls or gate them on `smelt.frontend.is_interactive()`. The
capability map below groups namespaces by tier.

## Gotchas

- **`Reg`-returning registrations.** `smelt.keymap.set`, `smelt.cmd.register`,
  `smelt.tools.register`, etc. return a `Reg` table with `:remove()`. Hold onto
  it if you want to unregister later; otherwise reload simply re-runs `init.lua`
  and re-registers.
- **Unknown setting/chord/mode keys raise.** Better to fail loud than silently
  no-op. Check the recipes above for valid values.
- **Hot reload wipes the Lua context.** Don't rely on module-local state or
  signal values surviving a `/reload`. Keep plain data that needs to carry over
  in `smelt.state.get(name)`, or `smelt.state.persistent(name)` to survive a
  restart. Keep handles such as windows and timers in module locals.
- **`.smelt/` requires trust.** After creating or editing project config, the
  user must run `/trust` before the reload. A reload while the project is not
  trusted skips all of `.smelt/`: its commands and keymaps go away and its
  settings revert until the user trusts it and reloads again.
- **Don't hand-edit `_meta/` stubs or `docs/docs/reference/api/`**. Those are
  auto-generated by `cargo xtask gen-lua-docs` from the Rust side. The same is
  true for the capability-map region of this skill.
- **The builtins dir is read-only.** Edits to `$XDG_DATA_HOME/smelt/builtins/`
  are wiped on the next smelt upgrade. Make changes under `~/.config/smelt/` or
  `./.smelt/`.
- **Preserve existing config when editing `init.lua`.** Always `Read` the file
  first, then `Edit` the specific lines you're changing. Never overwrite the
  whole file from a template, you'll wipe the user's providers, MCP servers,
  permissions, and custom plugins. If `init.lua` doesn't exist, create a minimal
  one with only the lines the request needs.

## Lua capability map

This compact map lists public namespaces by runtime tier and purpose. For exact
functions, signatures, parameter shapes, and return records, open the matching
`_meta/<stem>.lua` stub under the builtins directory
(`$XDG_DATA_HOME/smelt/builtins/lua/smelt/_meta/`).

<!-- API_INDEX_BEGIN -->
<!-- This region is auto-generated by `cargo xtask gen-lua-docs`. Do not edit by hand. -->

Use the generated Lua API reference for complete signatures and types.

### Host tier

- `smelt.agent` - Agent-facing prompt customization for Lua plugins.
- `smelt.auth` - Authenticated provider helpers.
- `smelt.build` - Compile-time build identity and version metadata for plugins.
- `smelt.builtins` - Opt out of bundled `smelt.<dotted>` modules.
- `smelt.cli` - Declare and read CLI flags and subcommands from Lua.
- `smelt.clipboard` - Read and write the system clipboard.
- `smelt.diff` - Compact unified-patch indexing, metadata and expandable context folds.
- `smelt.document` - Indexed read-only documents shared by native data providers and Lua-created windows.
- `smelt.events` - Occurrence-oriented subscriptions for events such as `turn_start`, `tool_start`, and `turn_complete`.
- `smelt.files` - Workspace file search.
- `smelt.frontend` - Query whether the frontend can prompt a user (TUI vs headless).
- `smelt.fs` - Filesystem access.
- `smelt.fuzzy` - Fuzzy-match ranking: Smith-Waterman alignment that favors path and word boundaries.
- `smelt.git` - Asynchronous Git repository facts, history, read-only revision comparisons, explicit file or range staging, and discarding unstaged changes.
- `smelt.html` - Convert HTML documents to markdown or plain text.
- `smelt.http` - Asynchronous HTTP get/post.
- `smelt.image` - Image file detection and base64 data-URL loading.
- `smelt.ipc` - Project-local datagrams between Unix endpoints in the same namespace.
- `smelt.json` - Encode/decode JSON for Lua plugins.
- `smelt.keymap` - Key bindings, global or per keymap scope.
- `smelt.layout` - Declarative, width-independent content layout primitives for transcript/tool display.
- `smelt.log` - Structured JSONL log entries written to the engine log file.
- `smelt.lsp` - Generic stdio Language Server Protocol client.
- `smelt.mcp` - Config-time MCP server registration.
- `smelt.messages` - Persistent message log with full bodies and tracebacks.
- `smelt.os` - Environment and system primitives: environment variables, platform, cwd, executable path, opening URLs.
- `smelt.path` - Pure path arithmetic: normalize, join, relative, expand, display, etc.
- `smelt.perf` - Perf instrumentation: scope timers, the collection toggle, and snapshots of the samples.
- `smelt.process` - Run subprocesses and manage contained shell jobs.
- `smelt.provider` - Register custom model providers and list the registered ones.
- `smelt.reg` - Helpers for constructing `Reg` handles.
- `smelt.rpc` - JSON-RPC 2.0 with a child process over its stdin and stdout, each message framed with a `Content-Length` header as in LSP, for language servers and other stdio servers.
- `smelt.sandbox` - The OS sandbox (bubblewrap on Linux, Seatbelt on macOS) that confines commands to what their access allows, so a mistake cannot change files outside the project.
- `smelt.settings` - Metatable-backed proxy table for preferences.
- `smelt.shell` - POSIX shell command quoting.
- `smelt.signal` - Named reactive values.
- `smelt.skills` - List and load skill content from the SkillLoader populated at startup.
- `smelt.sqlite` - Asynchronous SQLite databases and read-only usage data.
- `smelt.state` - Per-plugin state.
- `smelt.task` - Structured concurrency for yielding code: run functions together with `all` and `race`, bound one with `timeout`, and park on an outside completion with `external` until `resume` delivers its value.
- `smelt.text` - Terminal-cell measurement and pure text formatting.
- `smelt.time` - Clock reads, parsing and formatting.
- `smelt.timer` - One-shot and recurring timer callbacks.
- `smelt.tools` - Register, patch, call, and list plugin tools for the engine.
- `smelt.transcript.groups` - Declarative transcript display grouping.
- `smelt.trust` - Query and mutate the per-project content trust store.

### UiHost tier

- `smelt.banner` - Startup banner extension point.
- `smelt.bar` - Bars: rows of items from named sources, laid out as a filled strip or a rule.
- `smelt.buf` - Buffer handle constructor.
- `smelt.confirm` - Confirm dialog primitives - preview dispatch and choice resolution.
- `smelt.dialog` - Docked and centered dialogs.
- `smelt.history` - Prompt history entries and search.
- `smelt.input` - Single-line input handle constructor.
- `smelt.list` - Selectable list of arbitrary items.
- `smelt.overlay` - Overlay handle constructor.
- `smelt.paint` - Register Lua callbacks against custom paint regions.
- `smelt.picker` - Pickers: choose one item from a list.
- `smelt.style` - Compose shared style values without resolving their theme references, or resolve a current style snapshot.
- `smelt.terminal` - Terminal integration helpers.
- `smelt.tips` - Discovery tips shown in the prompt bar and banner.
- `smelt.vim` - Vim state: the mode of the focused vim-enabled surface and the highlights of `/` and `?` search.
- `smelt.win` - Window handle constructor.
- `smelt.work` - Push background work-state tokens.
- `smelt.workspace` - Projects attached to the current session.
- `smelt.worktree` - Managed git worktrees that smelt creates under `smelt.settings.worktree_root`.

### Mixed tier

- `smelt` - Root smelt namespace.
- `smelt.cmd` - Register and list slash commands.
- `smelt.engine` - LLM engine state, auxiliary asks, and request and response hooks.
- `smelt.mode` - Agent modes.
- `smelt.model` - Model selector.
- `smelt.notify` - Each notice adds its full body to `smelt.messages`.
- `smelt.permissions` - Decide which agent tool calls run, ask, or are denied.
- `smelt.prompt` - The main editable input surface: win handle, text get/set, and cursor control.
- `smelt.reasoning` - Reasoning-effort selector.
- `smelt.session` - The running session: id, live status, model-visible messages and context checkpoints.
- `smelt.theme` - List bundled colorschemes, or apply, read, and override the active one.
- `smelt.transcript` - Transcript display policy and rendered transcript inspection.
- `smelt.ui` - Screen layout: leaf, frame, box and split nodes for overlays, dialogs, decorations and the main layout composer.

<!-- API_INDEX_END -->
