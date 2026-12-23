---
title: "Windows, layouts and dialogs"
description: "Compose buffers, windows and layouts into overlays, dialogs and pickers for a smelt Lua plugin."
---

# Windows, layouts and dialogs

Build UI from three primitives:

| Primitive   | Role                                                     |
| ----------- | -------------------------------------------------------- |
| `smelt.buf` | Text, styled spans and marks                             |
| `smelt.win` | A buffer's view, input behavior and window options       |
| `smelt.ui`  | Window arrangement, frames, padding and resizable splits |

These APIs require the terminal UI. Call `:wait()` on a dialog or picker
from a [coroutine](async.md#where-you-can-wait).

## Opening files

Use the bundled file surface to open a path from a plugin action, rather than
building a second preview or launching a process:

```lua
local editor = require("smelt.editor")
editor.open("src/main.rs", { line = 42, column = 5 })
```

Positions start at 1. Omit `mode` to honor `smelt.settings.editor.default`.
Set `mode = "view"` or `mode = "edit"` to stay in smelt. Editing can create
a new file. Add `placement = "right"` to pin it beside the conversation, with
`focus = false` to keep typing in the prompt. `autosave = true` saves edits
after a pause and on close. `editor.pinned()` returns the pinned file, which
answers `:focused()`, `:dirty()` and `:close()`.
See [file controls](../guide/prompts.md#find-and-open-files).

`file.edit` inherits the editor actions. `Enter` copies leading whitespace
and `Tab` inserts a literal tab. To start new lines without indentation:

```lua
smelt.keymap.set("i", "<CR>", "newline", { scope = "file.edit" })
```

## Shared styles and spans

Buffer marks, styled text, window backgrounds, titles, bars and paint use the
same style value: a theme-group name or a `smelt.Style` table. A table can use
`hl_group` as a base and override individual attributes:

```lua
local style = { hl_group = "Comment", fg = "#88bbff", underline = true }
local buf = smelt.buf.new()
buf:set_lines({ { { text = "info", style = style } } })
local win = smelt.win.new(buf, { style = style, surface = "inert" })
```

Colors accept RGB (`{ r, g, b }` or `"#rrggbb"`), ANSI slots (`0` to `255`),
ANSI names (`"red"`, `"darkblue"`), theme-group names (`"SmeltAccent"`), or
`false` for the terminal default. RGB channels are rounded and clamped to
0-255. Colors read back from smelt use the same forms.

`smelt.style.merge(base, patch)` combines styles without changing the inputs or
resolving theme references; explicit `false` values remain intact.
`smelt.style.resolve(style)` returns a resolved snapshot. String window styles
follow theme changes; window style tables resolve when configured. Selection,
copy and range options belong to marks, not styles.

For colorschemes, see [Themes](../customize/appearance.md#themes). For all style
fields, see [`Style`](../reference/api/types.md#smeltstyle).

## Overlays

An overlay is a floating or docked window. Create a buffer, attach it to a
window, and mount the window in an overlay:

```lua
local buf = smelt.buf.new()
local win = smelt.win.new(buf, { surface = "inert" })

smelt.overlay.new({
  title     = { { text = " perf ", style = { bold = true } } },
  anchor    = "screen_at",
  corner    = "ne",
  width     = 44,
  height    = 14,
  modal     = false,
  draggable = true,
  layout    = smelt.ui.leaf(win),
})
```

**Anchor** decides where the overlay lives:

| Anchor                                | Placement                                                                              |
| ------------------------------------- | -------------------------------------------------------------------------------------- |
| `dock_bottom` (default)               | Bottom screen edge, optionally inset by `above_rows`                                   |
| `dock_top`, `dock_left`, `dock_right` | Docked to that screen edge                                                             |
| `center`                              | Centered on screen                                                                     |
| `screen_at`                           | Inset from `corner` by `row` and `col`, including after a resize                       |
| `cursor`                              | Follow the caret with optional `corner`, `row_offset` and `col_offset`                 |
| `region`                              | Inside a [named region](#anchoring-overlays-to-layout-regions); use `target`, `attach` |
| `popup`                               | Above a named `target`, or below a target at the top edge                              |
| `win`                                 | Attached to another window; pair with `target`, `attach`, `row_offset`, `col_offset`   |

**Size**: set `width` and `height` in cells, as a percentage like `"50%"`,
or use `"fill"` or `"fit"` (the default). Use `max_width` and `max_height` to
cap the result. Percentages use the screen, or the available area for `region`
and `popup` anchors.

Reopening a named overlay keeps its identity and any size the user set.
Omitted options return to their defaults, including the keymap scope. To change
only the layout, call `overlay:set_layout(node)`. Unknown options and fields
that don't apply to the chosen anchor raise an error.

## Dialogs

| To...                                                      | Use                                       |
| ---------------------------------------------------------- | ----------------------------------------- |
| Open a modal immediately                                   | `smelt.dialog.new(spec)`                  |
| Ask a question without interrupting typing or another view | `smelt.ui.request(function(ask) ... end)` |
| Let users choose where a named view opens                  | `smelt.ui.show(spec)`                     |

For a tool or task, build the windows inside `ui.request`. It guards the first
page against stray keystrokes. Each `ask(spec)` waits for an answer; call it
again for another page.

```lua
local choice = smelt.ui.request(function(ask)
  local menu = smelt.dialog.menu({ "save draft", "publish" })
  return ask({ title = "next step", panels = { { menu:win() } } })
end)
```

`spec.panels` stacks windows or layout nodes as `{ win_or_node, height? }`.
A single panel without a height fills the body.

| Constructor                      | Window                                                       |
| -------------------------------- | ------------------------------------------------------------ |
| `smelt.ui.text(opts)`            | Read-only `text`, `markdown`, styled `lines` or a live `buf` |
| `smelt.dialog.menu(items, opts)` | Numbered choices; `menu:win()` is the window                 |
| `smelt.input.new(opts)`          | Single-line text input; `input:win()` is the window          |
| `smelt.list.new(opts)`           | Filterable list of any items; `list:win()` is the window     |

Pass `lines = function() ... end` to `ui.text` to load rows asynchronously.
The window shows a loading row or error and cancels the task on panel teardown.

For inline charts, `ui.progress(ratio)` returns styled spans, `ui.meters(rows)`
returns aligned lines, and `ui.sparkline(values)` returns a string.

`smelt.dialog.new(spec)` returns a dialog. `dialog:wait()` returns the value
passed to `dialog:resolve(value)`, or `nil` on dismissal. A menu resolves to
`{ index, item }` unless you supply `on_submit(dialog, choice)`.

Use `spec.on_submit(dialog, event)` for Enter in any panel and
`spec.on_dismiss(dialog)` for Esc, Ctrl+C or an outside click. In a `win:key`
callback, `smelt.dialog.current()` returns the top modal. For read-only views,
`scope = "dialog.view"` adds `q` to close; `"dialog.viewer"` also adds `?`.

Sheets and short reports (`height = "fit"` or `max_height`) dock at the prompt.
Lists and views start at 100% height in the `workspace` region, leaving the
bars visible. Drag the top edge to resize, or set `resizable = false` to lock
the height. Use `placement = "page"` to show a sheet there too.

Call `dialog:detail(spec)` with fresh windows to keep the browser's height.
Esc restores the list and scroll position. Docked and embedded lists open a
separate modal. For live updates, return a timer from `on_show`. It stops
when the page hides and restarts on return.

### When an agent can interrupt

`smelt.dialog.defer()` postpones both questions and permission prompts. The
bundled function waits for 1500 ms of keyboard inactivity if you have a draft.
The host checks again while a request waits. Keep the function cheap and avoid
side effects. For example, wait for a pause even if the prompt is empty:

```lua
function smelt.dialog.defer()
  local idle = smelt.terminal.key_idle_ms()
  return idle ~= nil and idle < 2000
end
```

If `defer` raises an error, smelt reports it and skips that delay. User-owned
modals, focused viewers and pickers still keep focus. An opening key guard
protects against accidental choices when control changes hands.

### Replace the approval dialog

Override `smelt.confirm.open(request)` to present tool permissions. Read
`request:info()` for this request's `handle_id`, tool name, arguments, access,
path and scope. Unlike the `confirm_requested` signal, this snapshot stays
with the request even if another one opens. `request:preview(width)` renders
the tool preview into a read-only buffer or returns `nil` when unavailable.

Open a new `blocks_agent = true` modal before returning. From its actions, call
`request:resolve(decision, message)` and close the dialog on success. Decisions
are `"yes"`, `"no"`, `"session"` or, only with a scope, `"session_path"`. A
handle works once, only from its own active modal and after the opening key
guard expires. An error, missing modal or close without a choice denies the
call. Subscribe to `confirm_resolved` and close on the matching `handle_id`
too: a mode change can settle a request while its dialog is open. Remove the
subscription in `on_close`.

### Extend a layout

Run `/ui` to inspect targets before opening them. `ui.slots()` lists supported
options and flags structural targets and viewer destinations. `ui.sources(name)`
lists panels or layout stages. For example, `ui.sources("usage")` shows the
panels shared by `/usage` and `/cost`.

Declare a plugin's default panels once. Each `ui.slot` can mount a subset:

```lua
local ui = smelt.ui
local target = ui.declare("my_view", {
  host = "viewer", panels = { "summary", "details" },
})
```

Use [`ui.source`](../reference/api/ui.md#smeltuisource) to add or replace a panel:

```lua
local ui = smelt.ui
ui.source("stats", "heading", function()
  return ui.text({ text = "my dashboard" })
end, { order = 5 })
```

Return a fresh window or layout, `nil` to fall back, or wrap `ctx.next()` to
keep the previous panel, height and order. `ui.remove(target, name)` hides
a panel until you remove the returned handle.

Set `name` on dialogs and pickers to accept panels. Pickers and the `skills`,
`mcp` and `messages` browsers let sources follow the selection. Each browser
has `entries` and `preview` panels and a footer slot such as `skills.footer`.
Replace just the preview, keeping navigation and the action on Enter:

```lua
local ui = smelt.ui
local preview = ui.source("skills", "preview", function(ctx)
  local buf = smelt.buf.new({ readonly = true })
  ctx.on_select(function(skill)
    buf:set_source(skill and skill.location or "no selection")
  end)
  return ui.text({ buf = buf })
end)
-- preview:remove() restores the previous preview.
```

Use `ui.selection()` to share a selection with a slot or viewer. New panels
receive the current item immediately and unsubscribe when they close.

```lua
local ui = smelt.ui
local on_select, select_item = ui.selection()
local preview = ui.slot("myplugin.preview", { on_select = on_select })
list:win():on("cursor_moved", function() select_item(list:selected()) end)
select_item(list:selected())
```

In an overlay or main layout, add `{ preview, height = "fit" }` to a `vbox`.
Empty slots collapse.

### Rearrange a built-in

A slot stacks panels. A structural source rearranges existing nodes in
`ctx.parts`. This moves the `/files` preview to the left without changing
filtering, selection or what Enter does:

```lua
local ui = smelt.ui
ui.source("files", "root", function(ctx)
  local p = ctx.parts
  return ui.vbox({
    { p.input, height = 1 },
    { ui.hbox({
      { p.preview, width = "55%" },
      { p.list, width = "fill" },
    }), height = "fill" },
    { p.footer, height = "fit" },
  })
end)
```

Check `ctx.data.width` in cells and return `nil` to keep the previous layout
on narrow screens. Check optional parts before using them.

- `files`, `search`, `resume`: keep `list` and `input`. To replace the preview,
  put `p.extra` in its place and register a panel with `ctx.on_select` under
  `files.preview`, `search.preview` or `resume.preview`.
- `subagents`: keep `list` and, when present, `preview`.
- `diff`: both panes are available. Use `ctx.data.compact` and `ctx.data.focus`
  to keep the active pane visible when only one fits.
- `usage`: replace `pricing` and `provider` independently.
- `output`, `messages`, `session`, `context`: `ctx.data` contains the original
  output, log entries, session info or context breakdown, respectively.

Expose the same customization in a plugin. Declare the composer once at module
load, then call it for each instance, supplying nodes from your controller:

```lua
local ui = smelt.ui
local compose = ui.composer("notes", { root = { "list", "preview" } })
local function layout(list, preview)
  return compose("root", {
    parts = { list = list, preview = preview }, required = { "list" },
    default = ui.hbox({ { list, width = 24 }, { preview, width = "fill" } }),
  })
end
```

`overlay:set_layout(node)` retains unchanged slot factories. A window you
created outside a factory stays alive when hidden. Close any such unmounted
windows when the controller ends. The host cleans up windows still mounted
at close and all resources owned by retired factories.

### Replace presentation, keep behavior

Use `ui.configure` to choose where a viewer opens:

```lua
local ui = smelt.ui
local rule = ui.configure("stats", { placement = "screen.right" })
ui.configure("messages", { placement = "center", width = "70%", height = "40%" })
ui.configure("help", { placement = "docked" })
ui.configure("session", { placement = "page" })
-- rule:remove() restores the previous placement on the next open.
```

`/files`, `/search`, `/resume`, `/diff` and `/subagents` also accept `width`
and `height`. Standalone tools still fill the terminal.

For plugins, set `host` in `ui.declare` or pass it as the third argument to
`ui.composer`. Named rules reject unsupported options; `"*"` skips them.

| Host        | Options                                     |
| ----------- | ------------------------------------------- |
| `"viewer"`  | `placement`, `width`, `height`              |
| `"overlay"` | `width`, `height`                           |
| `"picker"`  | `window`                                    |
| Custom      | List the supported keys, e.g. `{ "width" }` |

Resolve custom defaults with `ui.presentation(name, { width = "85%" })`.
To host viewers in a sidebar, declare `ui.declare("my.sidebar", { destination = true })`
and mount `ui.slot("my.sidebar")` in your screen layout.

Screen viewers open without taking focus. `smelt.dialog.current("stats")`
finds a viewer by name. Reopening it replaces only that viewer; changing a
panel keeps its siblings mounted. Shared slots create separate windows per viewer.

To change the dialog frame, wrap the existing body:

```lua
local ui = smelt.ui
ui.source("dialog", "frame", function(ctx)
  if ctx.data.name ~= "help" then return end
  return ui.frame(ctx.parts.body, {
    border = "rounded", title = ctx.data.title, padding = 1,
  })
end)
```

The `body` stage receives the original layout. The `frame` stage receives its
result, `ctx.parts.header` and an optional `ctx.parts.footer`. Keep every body
window. Return just `ctx.parts.body` for a borderless dialog. Use `win:configure`
to style individual windows.

### Dialog hints

Hints appear on the statusline while the dialog has focus. An action shows
the user's binding and disappears when unbound. Use a literal pair for a gesture.

```lua
smelt.dialog.new({
  title = "notes", kind = "view", scope = "dialog.view",
  hints = { { action = "close", label = "back" }, { "drag", "select" } },
  panels = { { smelt.ui.text({ text = "Read me", interactive = true }) } },
})
```

`title`, `context` and `hints` can also be functions. For actions outside
the dialog's normal-mode bindings, set `scope` or `mode` on that hint.

## Layouts and resizable splits

Use `width` in `ui.hbox` and `height` in `ui.vbox`. `"fit"` sizes a child to
its content, `"fill"` shares leftover space, and `"grow"` measures like `"fit"`
but resizes like `"fill"`.

`smelt.ui.split(axis, opts)` creates a split with a draggable divider, and
`split:layout(first, second)` places two subtrees in it. A `"horizontal"` split
puts them side by side; a `"vertical"` split stacks them.

```lua
local ui = smelt.ui
local files = smelt.win.new(smelt.buf.new(), { surface = "list_inert" })
local changes = smelt.win.new(smelt.buf.new(), { surface = "readonly_text" })
local body = ui.split("horizontal", {
  size = 34, min_first = 26, min_second = 32,
}):layout(ui.leaf(files), ui.leaf(changes))
smelt.dialog.new({ panels = { { body } }, height = 20, focus = files })
```

The same `body` works in `smelt.overlay.new({ layout = body })`. `size` is the
initial extent in cells, a percentage, or `ratio:N/M` (default `"50%"`). It
sizes the first pane unless `pane = "second"`. Dragged sizes keep their ratio
on resize; use `resize = "cells"` for a fixed width.

If you rebuild the layout from a composer function, create the split once and
call `split:layout(first, second)` inside the composer, so the user's chosen
size is kept. `split:size()` and
`split:set_size()` save and restore it.

Pass `key = "my_view"` to `smelt.ui.split` to remember the user's size across
sessions. The split starts at the size the user last dragged it to, then at
`smelt.settings.splits.my_view`, then at `size`. Built-in views use the keys
`screen.left`, `screen.right`, `diff`, `file_finder` and `resume`:

```lua
smelt.settings.splits = { diff = 50, file_finder = "30%" }
```

Dragged sizes are stored in `~/.local/state/smelt/plugins/splits.json`. Delete
a key there to return that view to its default.

`smelt.ui.frame(body, { border = "single", padding = 1, title = "details" })`
adds chrome around any subtree. Frames are the only source of borders, titles
and padding; leaves, boxes and splits take none.

`win:resize("width", 4)` and `win:resize("height", -1)` resize the nearest split
(or the containing overlay), and `win:equalize()` balances splits. The built-in
keys are `Ctrl-W >`, `<`, `+`, `-` and `=`. In an overlay with several focusable
windows, `Ctrl-W w` / `W` (or `p`) cycle focus and `Ctrl-W h`/`j`/`k`/`l` move
to the nearest window on that side. With no window that way, focus returns to
the pane under the overlay. Modal focus still cannot leave its dialog.

`smelt.win.navigation:remove()` removes these bindings and their 750 ms timeout.
Use `smelt.win.current()` for the focused leaf, `smelt.win.move_focus(direction)`
to navigate inside an overlay, and `smelt.transcript.focus()` to read a transcript
at its current scroll position or at the end when following output. For example:

```lua
smelt.win.navigation:remove()
smelt.keymap.timeout("<C-w>", 1000)
smelt.keymap.set("", "<C-w>l", function()
  if not smelt.win.move_focus("right") then smelt.prompt.win:focus() end
end)
smelt.keymap.set("", "<C-w><lt>", function()
  local win = smelt.win.current()
  if win then win:resize("width", -2) end
end)
```

When a frame directly wraps a leaf, a title span with an `id` is a button:
pressing it fires the framed window's `press` event with `title = id`, so tabs
can live in the border:

```lua
local tabs = smelt.ui.frame(smelt.ui.leaf(list), {
  border = { all = "Comment" },
  title = { { text = " Files ", id = "files" }, { text = " Log ", id = "log" } },
})
list:on("press", function(event)
  if event.title then show(event.title) end
end)
```

Inspect mounted windows, rectangles, focus and scopes with `ui.windows()`.
Use `smelt.keymap.list({ scope = name })` to inspect a scope's bindings.

### The main screen

`screen.left` and `screen.right` are draggable from 60 columns. Stack panels
with `height` and `order`. Use `screen.top` or `screen.bottom` for full-width
rows, or `.before` and `.after` on `transcript` and `prompt`.

```lua
local ui = smelt.ui
ui.source("screen.right", "notes", function()
  return ui.text({ text = "Project notes" })
end, { height = "fill" })
```

For structure, wrap `screen`'s `root` (everything), `body` (between bars) or
`center` (inside sidebars). These run on resize: reuse windows or place slots.
Move the statusline above the body without rebuilding the sidebars or prompt:

```lua
local ui = smelt.ui
ui.source("screen", "root", function(ctx)
  local p = ctx.parts
  return ui.vbox({
    { p.top, height = "fit" },
    { p.headerline, height = ctx.rows.headerline },
    { p.statusline, height = ctx.rows.statusline },
    { p.body, height = "min:6" },
    { p.bottom, height = "fit" },
  })
end)
```

`ctx.rows` carries the measured heights of `headerline` and `statusline`
at the root, and `prompt` in the center. Reuse them to reserve those rows
on short terminals. `body` offers `left`, `center` and `right`. `center` offers `transcript`,
`prompt` and their before/after slots. During a docked interaction it offers
`transcript` and `dialog` separately. Keep the active dialog exactly once.
`ctx.rows.dialog` is the suggested height, including manual resizing. Use
`ctx.data.dialog_expanded` to choose a different layout on expansion:

```lua
smelt.ui.source("screen", "center", function(ctx)
  local p = ctx.parts
  if not p.dialog or ctx.data.term_w < 100 then return ctx.next() end
  if ctx.data.dialog_expanded then return p.dialog end
  return smelt.ui.hbox({
    { p.transcript, width = "40%" },
    { p.dialog, width = "fill" },
  })
end)
```

Use `ctx.next()` to wrap the whole stage, optionally passing adjusted
`ctx.data` for smaller dimensions:

```lua
smelt.ui.source("screen", "center", function(ctx)
  return smelt.ui.frame(ctx.next(), { border = "rounded" })
end)
```

## Anchoring overlays to layout regions

Use `ui.region(name, node)` to mark a screen subtree without adding rows or
padding. An overlay follows the region's current bounds, even when the layout
changes after the overlay opens. For example, place an indicator over the
bottom right of the workspace, clear of the statusline wherever you move it:

```lua
local ui = smelt.ui
smelt.overlay.new({
  anchor = "region", target = "workspace", attach = "se",
  layout = ui.leaf(ui.text({ text = "Indexing" })), modal = false,
})
```

The default `screen.root` parts include the `workspace` region on `body`.
`smelt.prompt.node()` marks `prompt` around the queue, bars and editor, leaving
its auxiliary row free for popups. If you build your own prompt, wrap its input
group in `ui.region("prompt", group)` to position completions and notices.
Without that region they follow the input window itself.

Use `anchor = "popup"` to fit above a region, or below one at the top of
the screen. Percentages use the available area. Region names must be unique
within the mounted screen. A missing or empty region hides a non-modal overlay
until it returns. For a popup you can supply `fallback = smelt.prompt.win`
to follow a window instead. A modal falls back to the screen so it stays reachable.

## Replace notices

`smelt.notify` logs each message, then the TUI emits a `notice` event. The
bundled toast is one subscriber. Remove it in your config to choose how to
show notices, without changing callers or `/messages`. For example, show the
latest notice for three seconds at the top of the screen:

```lua
smelt.notify.toasts:remove()
local overlay, timer
smelt.events.on("notice", function(n)
  if timer then timer:remove() end
  if overlay then overlay:close() end
  local text = n.source .. ": " .. n.body:match("^[^\r\n]*")
  overlay = smelt.overlay.new({
    layout = smelt.ui.leaf(smelt.ui.text({ text = text, wrap = false })),
    anchor = "dock_top", width = "100%", height = 1, border = false, modal = false,
  })
  timer = smelt.timer.after(3000, function()
    overlay:close()
    overlay, timer = nil, nil
  end)
end)
```

Each event includes the full `body`, even when consecutive repeats share one
log entry. The bundled `widgets/toasts.lua` also uses `kind`, `sticky`, `scope`,
`operation` and `session_id` to style notices and retire errors when the
matching operation recovers. See `notice_invalidated` in `smelt.notify`.

## Attachment and shell views

To replace the picture above the prompt, call
`smelt.prompt.attachment_preview:remove()` and observe the `prompt_attachment`
signal. Its `row` and `col` are zero-based screen cells at the painted caret,
including during a mouse press. It becomes `nil` when the caret leaves the
attachment. Find the matching `image:key()` in `smelt.prompt.attachments()`.
`image:fit(48, 12, "bottom")` returns a picture or `nil`. `picture:size()`
returns its width and height. Show `picture:buffer()` in a window with the
`inert` surface. Use `image:prewarm` with the same arguments to prepare the
picture in the background.

`smelt.cmd.shell_panel:remove()` removes the viewer for `:!command`, not the
shell supervisor. Subscribe to the `shell` event before running a command.
Track its `id` from `start` through `output` batches to `exit`. Replace the
live preview with the final `text` on exit. `smelt.cmd.cancel_shell(id)`
only stops that execution, so closing an old viewer cannot stop a later job.
Prompt `!command` output belongs to the transcript instead.

## Programs in windows

`smelt.program.open` runs a program over the session, such as an editor, a
file manager or a shell. The session keeps working behind it, and the page
closes when the program ends. A program that leaves text on the screen keeps
the page open to read it, unless you pass `keep = false`. Two slash commands,
`/sh` for a shell and `/lazygit`:

```lua
smelt.cmd.register("sh", function()
  smelt.program.open({ os.getenv("SHELL") or "sh" }, { keep = false })
end, { desc = "open a shell" })

smelt.cmd.register("lazygit", function()
  smelt.program.open({ "lazygit" }, {
    on_exit = function(status)
      if status.code ~= 0 then smelt.notify.warn("lazygit failed") end
    end,
  })
end, { desc = "open lazygit" })
```

The first item is the program and the rest are its arguments, with no shell in
between. For shell syntax, run `{ "sh", "-c", "make 2>&1 | less" }`.

The program gets every key, Esc and Ctrl+C included. Press `Ctrl+\ Ctrl+N` to
browse its output instead: scroll, search, select and copy as in any viewer,
then press `i` to type again. The mouse wheel and a drag also browse the
output, unless the program reads the mouse itself. While browsing, `Ctrl+X`
stops the program.

While you type into a program, only keys bound in Terminal mode (`"t"`) work.
Rebind the default in keymap scope `program`, or bind a key for every program:

```lua
smelt.keymap.set("t", "<C-g>", "browse", { scope = "program" })
smelt.keymap.set("t", "<F5>", function() smelt.notify.info("still here") end)
```

Use `smelt.program.new` to place the window yourself. It returns a handle with
the window, the output as text, and events. This one keeps a log in the corner,
and a name keeps the program across `/reload`. For keys of its own, give the
window a scope that extends `program`:

```lua
local function show_log()
  local log = smelt.program.new({ "tail", "-f", "server.log" }, { name = "log" })
  smelt.overlay.new({
    name = "log", title = "server log", border = "single", modal = false,
    anchor = "dock_right", width = 60, height = 12, layout = smelt.ui.leaf(log:win()),
  })
end

-- Fails while the config loads for the first time: no program runs yet.
if not pcall(show_log) then smelt.events.on("ready", show_log) end
```

Closing the window ends its program. smelt asks before it quits while one runs.
Programs in windows need Linux or macOS.

## Text editors

A window with `surface = "editable_text"` edits multi-line text as the prompt
does: the keys of keymap scope `editor`, Vim when `vim_enabled` is true, and
undo up to the buffer's `undo` limit. Each edit fires `text_changed` with the
text, and Enter outside Vim Insert mode fires `submit`. A note kept in a file:

```lua
local file = smelt.path.expand("~/.local/state/smelt/note.md")
local buf = smelt.buf.new({ undo = 1000 })
buf:set_source(smelt.fs.read(file) or "")
local win = smelt.win.new(buf, { surface = "editable_text", vim_enabled = smelt.settings.vim })
win:on("text_changed", function(ev) smelt.fs.write(file, ev.text) end)
smelt.overlay.new({
  anchor = "center", width = "80%", height = "70%", modal = true,
  layout = smelt.ui.leaf(win),
})
win:focus()
```

`:q` or `:wq` in Vim Normal mode closes the overlay. A modal overlay also closes
on Esc in Normal mode and on Ctrl-C; pass `modal = false` to close it only with
`:q`. Set `gutter = "line_numbers"` to reserve at least four digits for line numbers.

## Large read-only views

Use `win:document()` for large read-only files and diffs. It loads only the
visible rows into the window.

```lua
smelt.spawn(function()
  local snapshot, err = smelt.git.diff()
  if not snapshot then smelt.notify.error(err); return end
  local buf = smelt.buf.new()
  local win = smelt.win.new(buf, { surface = "readonly_text", vim_enabled = true })
  win:document(snapshot.diff:document())
  smelt.overlay.new({
    anchor = "center", width = "90%", height = "80%", modal = true,
    layout = smelt.ui.leaf(win),
  })
  win:focus()
end)
```

- `smelt.document.text(text)` builds a document from plain text;
  `smelt.diff.parse(patch)` from a unified patch. `smelt.git.diff()` loads and
  indexes off the UI thread.
- A document can back several windows, each with its own scroll and cursor.
  `win:document(nil)` restores the original buffer.
- Syntax highlighting arrives in the background; text and navigation work
  immediately.
- `smelt.git.index(diff, sel, action)` stages or unstages the files
  (`sel = { files = { first, last? } }`) or the hunks of document rows
  (`sel = { rows = { first, last? } }`) within one section (`"stage"`,
  `"unstage"` or `"toggle"`), without touching the worktree. It returns `true` or `nil, err`; load a
  fresh snapshot with `smelt.git.diff()` to show the result.

The bundled `smelt.plugins.diff` plugin, built from
[`smelt.diff_viewer`](https://github.com/leonardcser/smelt/tree/main/runtime/lua/smelt/diff_viewer),
shows the full pattern with a file tree, folding and refresh.

## Command entry and live search

`smelt.cmd.command_line:remove()` closes the bundled input and removes its
normal-mode bindings for `:`, `/`, `?`, `n`, `N`, `*`, `#` and search dismissal.
The default controller in `smelt.widgets.command_line` uses `smelt.input.new`
for editing. It keeps separate histories for commands, shell escapes and each
search direction. Tab ranks visible entries from `smelt.cmd.list()` and cycles
through a `smelt.list` plus the original text. Use `smelt.cmd.run(":" .. text)`
after closing your input so commands like `:close` target the previous view.

Start a search **before** moving focus into the input. The handle stays bound to
that document. A new search supersedes the old one, so late callbacks cannot
change a newer search. For example, replace the controller with a forward-only
search at the top of the screen:

```lua
smelt.cmd.command_line:remove()
smelt.keymap.set("n", "/", function()
  if not smelt.vim.command_mode() then return false end
  local search = smelt.vim.begin_search()
  if not search then return false end
  local input = smelt.input.new({ prefix = "/", pad_left = 1 })
  local overlay = smelt.overlay.new({
    layout = smelt.ui.leaf(input:win()), modal = true, border = false,
    anchor = "dock_top", height = 1, width = "100%",
    on_close = function() search:cancel() end,
  })
  input:on("change", function() search:preview(input:text()) end)
  input:on("submit", function()
    search:confirm(input:text())
    overlay:close()
  end)
  input:key("<Esc>", function() overlay:close() end)
end)
```

Use `smelt.vim.repeat_search(true)` to step against the search direction,
`smelt.vim.search_word()` to start a whole-word search and
`smelt.vim.clear_search()` to drop highlights. The editor handles matching,
Unicode positions, restoring the original view on cancellation and loading
matches from transcript history.

## Pickers

`smelt.picker.new(spec)` opens a picker of strings or
`{ label, description, current, search_terms }` records. Set `current = true`
to mark a value with a check without moving the cursor. `picker:wait()` returns
`{ index, item, action }` or `nil` on dismissal.

With `placement = "prompt_docked"`, typing filters items. Labels match by words,
prefixes and initials, so `rp` finds `resume-picker`. A row whose label does not
match is still listed, below the label matches, when its description or
`search_terms` contain the typed text. The matched text is highlighted with the
`SmeltMatch` group. Pass `rank` to order rows yourself.
The first result sits closest to the input, even with the prompt at the top.
Arrow keys move in screen order. `picker:move(1)` always selects the next result.
Dismissing the picker restores the draft, attachments, cursor and undo history.
For a custom picker that borrows the prompt, take `local lock = smelt.prompt.acquire()`
and `local restore = smelt.prompt.save_draft()` before editing. Call `restore()` on
cancel, then `lock:remove()` on either cancel or submit. A restore works only once
and cannot overwrite a draft in a different session.

```lua
smelt.spawn(function()
  local choice = smelt.picker.new({
    items = { "first", "second", "third" },
    placement = "prompt_docked",
  }):wait()
  if choice then smelt.log.info("picked " .. choice.item) end
end)
```

`smelt.cmd.register_picker(name, spec)` registers a slash command that opens a
prompt-docked picker and returns a `Reg` that removes the command.

Pass `render(item)` to `smelt.picker.new` or a completer specification to return
a display string or a picker row (`label`, `description`, `prefix`, and styles).
Filtering, selection callbacks and acceptance still use the original items.

`require("smelt.widgets.file_row").picker` is the shared file-row formatter.
Wrap it to customize `@`, path completion and `/files` together.

Window settings merge by property when the picker opens. This gives all
pickers the same padding and replaces the whole `model` style:

```lua
smelt.ui.configure("*", { window = { pad_left = 2 } })
smelt.ui.configure("model", {
  window = { style = { bg = "#112233" } },
})
```

Rearrange any picker without replacing its provider, filtering or submit action.
For example, put the `model` contributions beside the list and bind another key:

```lua
local ui = smelt.ui
ui.source("picker", "root", function(ctx)
  if ctx.data.name ~= "model" or not ctx.parts.header then return ctx.next() end
  return ui.hbox({
    { ctx.parts.list, width = "fill" },
    { ctx.parts.header, width = "35%" },
  })
end)
smelt.keymap.set("", "<C-y>", "submit", { scope = "picker" })
```

The `picker` scope extends `list.nav`; `picker.prompt` adds `complete`.
Use `picker:selected()`, `picker:move(delta)` and `picker:submit()` to drive
an open picker. Movement is in result order, even when the best match is
at the bottom. A panel in a named picker gets the controller as `ctx.data`.

`picker:win()` is `nil` until the first rows load. Don't rewrite the backing
buffer: the picker fills it as the user scrolls. The bundled picker uses
`smelt.list` and an ordinary `smelt.overlay`. Set `input = some_window` on a
non-modal overlay to borrow that window's focus. The overlay's keymap scope
then follows the input's own scope. A click outside both sends `dismiss` to
the overlay. A popup can use `anchor = "cursor"` with `row_offset = 1` to
follow the caret instead of a screen region.

For a different picker frontend, put an input and a list in a dialog. The
list's `render(item, width)` returns a row with `text`, `spans` or `cells`,
optionally with `marks`. Rendering starts once the window has a positive
content `width` in cells.
Use `list:set_empty_text(text)` to update the placeholder without changing the
items. `smelt.list.nav` drives the list from the input:

```lua
local input = smelt.input.new({ placeholder = "filter", pad_left = 1, pad_right = 1 })
local query = ""
local list = smelt.list.new({
  surface = "list_inert",
  items = { "alpha", "beta", "gamma" },
  render = function(item) return { text = item } end,
  filter = function(item) return item:find(query, 1, true) ~= nil end,
})
input:win():on("text_changed", function(event)
  query = event.text or ""
  list:refresh()
end)
input:win():scope("list.nav", smelt.list.nav(function(delta) list:move_cursor(delta) end))
smelt.dialog.new({
  panels = { { input:win(), height = 1 }, { list:win(), height = "fill" } },
  focus = input:win(),
  height = 10,
  on_submit = function(dialog) dialog:resolve(list:selected()) end,
})
```

### Customize list rows

Use [`smelt.list.extend`](../reference/api/list.md#smeltlistextend) to edit a
built-in row without taking over navigation, search or previews. For example,
replace the age in `/resume` with the session slug when there's room:

```lua
smelt.list.extend("resume", "my.slug", function(next, session, width)
  local row = next(session, width)
  for i, cell in ipairs(row.cells or {}) do
    if cell.name == "age" and session.slug and width >= 80 then
      row.cells[i] = { name = "slug", text = session.slug, style = "Comment" }
    end
  end
  return row
end)
```

The first name identifies the list, the second identifies your extension.
Later extensions wrap earlier ones. Call `next` to keep their work or return
another row, such as `{ text = session.display_title }`. If an extension raises
an error or returns `nil`, the previous renderer supplies the row. Remove a
registration with `reg:remove()`. Changes take effect on the next render.

For your own list, give `smelt.list.new` a `name` and return fresh cells from
`render`. The list lays them out after extensions run. Fixed widths (`w`) and
natural text widths come first. Flexible cells (`flex = true`) share the rest.
Set `min` to hide a cell on narrow screens or `max` to cap its natural width
without padding short labels.

To replace a whole panel instead, use `smelt.ui.source`. For example, a
`preview` source on `ps` receives the selected process through `ctx.on_select`
on navigation and refresh. The default preview only reads output when mounted.

### Virtual rows

`smelt.list` formats only the viewport and a small margin. A renderer can be
called again when a row returns to view. Keep it free of side effects. Filters
still scan the source. For an already indexed source, supply a sequence with
`__len` and `__index` and omit the filter. `list:cursor()` always returns the
logical index, even when `reverse = function(win) ... end` changes the display
order. `anchor = "bottom"` independently pads a short list at the top.

For a custom view, project rows into a scratch buffer from a retained window
renderer. The requested range is inclusive. Buffer rows and marks are local
to that range. Window cursor and scroll positions are absolute.

```lua
local buf = smelt.buf.new()
local win = smelt.win.new(buf, { kind = "list", wrap = false })
win:set_renderer(function()
  win:project_rows(1000000, function(first, last)
    local lines = {}
    for i = first, last do lines[#lines + 1] = "Row " .. i end
    buf:set_lines(lines)
  end)
end)
smelt.dialog.new({ panels = { { win } }, height = 12 })
```

## Window events and marks

To decorate an existing buffer, subscribe to window events and draw marks in a
namespace you own:

```lua
local prompt = smelt.prompt.win
local ns     = smelt.ns("my_plugin")

prompt:on("text_changed", function()
  local buf = prompt:buf()
  if not buf then return end
  buf:clear_ns(ns):mark(ns, 1, 0, {
    end_col  = 999,
    style = "DiagnosticHint",
    priority = 200,
  })
end)
```

Event names and `mark` options are type-checked in your editor. Window options
are validated before any change is applied; unknown keys, invalid types and
unknown enum values raise at the call site.

## Text and transcript references

`smelt.text.references` finds references without checking the filesystem.
`start_byte` and `end_byte` are zero-based offsets, with the end excluded.

```lua
local refs = smelt.text.references("See `src/main.rs:42`", { format = "markdown" })
assert(refs[1].path == "src/main.rs" and refs[1].line == 42)
```

[`smelt.transcript.references`](../reference/api/transcript.md#smelttranscriptreferences)
searches completed blocks, including folded ones. It defaults to assistant
text. To include tool calls and return only paths:

```lua
smelt.spawn(function()
  local refs, err = smelt.transcript.references({
    sources = { "assistant", "tool_summary", "tool_argument" },
    kinds = { "path" },
    limit = 10,
  })
  if not refs then error(err) end
  for _, ref in ipairs(refs) do print(ref.source, ref.path) end
end)
```

## Extending a completion picker

To add candidates to the `path` picker on `Tab`, return the exact prefix to
replace and the matching rows:

```lua
local reg = smelt.prompt.register_completer({
  extend = "path",
  candidates = function(before)
    if before == "doc." then
      return { prefix = before, items = { { label = "doc.md" } } }
    end
  end,
})
-- Later: reg:remove()
```

To reorder `@file` results, use `extend = "file"` with `rank(items, query)`.
Reorder the list in place without changing individual items.

Give your own `matches` provider a `name` to allow extensions. smelt merges
rows for the same prefix, removes duplicates, applies the provider's limit,
then runs rankers in registration order. `item_key` identifies duplicates
and keeps the same row selected across refreshes.

## Prompt suggestions

Register a source without enabling the [autocomplete plugin](bundled-plugins.md#autocomplete):

```lua
local sources = require("smelt.completers.sources")
local reg = smelt.prompt.register_completer(sources.references({ kinds = { "path" } }))
-- reg:remove() also stops refreshes and removes picker extensions.
```

For a custom source, register `{ inline = function(text, cursor) ... end }`.
Return the entire proposed prompt as `{ text = ... }` or `nil` to try the
next source. The function may yield. Automatic pickers take priority.

If candidates change independently of typing, use `attach(invalidate)` to
subscribe to updates. Call `invalidate()` when results change and return a
`smelt.Reg` for cleanup.

To preview a single edit, call `smelt.prompt.suggest` directly:

```lua
local suggestion = smelt.prompt.suggest({
  text = "please update the tests",
  partial = { text = "please update" },
  -- "accept", "partial", "dismiss", or "replaced" by another suggestion.
  on_end = function(reason) smelt.notify.info(reason) end,
})
-- Later, if it is still the one shown:
suggestion:remove()
```

`Tab` accepts the full edit, `Ctrl+Right` accepts `partial` if provided, and
`Esc` dismisses. Each target contains the entire resulting prompt. Its optional
`cursor` is a byte offset and defaults to the end.

A new suggestion replaces the previous one. If the prompt or cursor changes,
issue a fresh direct suggestion before accepting it. Typing into ghost text
shortens the preview immediately.

For other decorations of the prompt text, `smelt.prompt.mark(ns, start, opts)`
shows text at a byte or styles a range. Marks follow edits and wrap with the
prompt, and the cursor and copies skip their text.

## More UI building blocks

- [Bars and prompt layout](bars.md): statusline sources, prompt chrome and jump pills.
- [Paint and screen effects](paint.md): custom cell drawing, animation and pointer mapping.
- [Transcript rendering](transcript.md): semantic content, tool presentation and groups.
