---
title: "Windows and layouts"
description: "Compose buffers, windows, splits and overlays for a smelt Lua plugin."
---

# Windows and layouts

Everything on screen is made of three things:

| Primitive   | Role                                                     |
| ----------- | -------------------------------------------------------- |
| `smelt.buf` | Text, styled spans and marks                             |
| `smelt.win` | A buffer's view, input behavior and window options       |
| `smelt.ui`  | Window arrangement, frames, padding and resizable splits |

For something ready to use, see [Dialogs and pickers](dialogs.md). To change what
smelt already shows, see [Built-in views](views.md). All of this needs the terminal
UI.

## Overlays

An overlay floats above the screen or docks to an edge. Put a buffer in a window,
and the window in an overlay:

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

With `draggable = true`, people can move it by its title, as they can smelt's inspector:

<figure class="term term--keys" style="--cols: 84; --rows: 26" data-replay="../../assets/replays/home/window.json" aria-label="Opening the inspector with F12 and dragging it across the conversation" markdown="0"><pre class="term__screen" aria-hidden="true"></pre></figure>

**Anchor** decides where the overlay lives:

| Anchor                                | Placement                                                                            |
| ------------------------------------- | ------------------------------------------------------------------------------------ |
| `dock_bottom` (default)               | Bottom screen edge, optionally inset by `above_rows`                                 |
| `dock_top`, `dock_left`, `dock_right` | Docked to that screen edge                                                           |
| `center`                              | Centered on screen                                                                   |
| `screen_at`                           | Inset from `corner` by `row` and `col`, including after a resize                     |
| `cursor`                              | Follow the caret with optional `corner`, `row_offset` and `col_offset`               |
| `region`                              | Inside a [named region](#anchor-to-a-region); use `target`, `attach`                 |
| `popup`                               | Above a named `target`, or below a target at the top edge                            |
| `win`                                 | Attached to another window; pair with `target`, `attach`, `row_offset`, `col_offset` |

**Size**: set `width` and `height` in cells, as a percentage like `"50%"`,
or use `"fill"` or `"fit"` (the default). Use `max_width` and `max_height` to
cap the result. Percentages use the screen, or the available area for `region`
and `popup` anchors.

Opening an overlay with the same `name` again replaces it but keeps the size the
user gave it. Options you leave out return to their defaults. To change only the
layout, call `overlay:set_layout(node)`. An option that does not fit the anchor
raises an error.

### Anchor to a region

A region names a part of the screen, and an overlay anchored to it follows it when
the layout changes. This puts an indicator at the bottom right of the workspace,
clear of the statusline wherever that is:

```lua
local ui = smelt.ui
smelt.overlay.new({
  anchor = "region", target = "workspace", attach = "se",
  layout = ui.leaf(ui.text({ text = "Indexing" })), modal = false,
})
```

smelt's own regions are `workspace`, everything between the bars, and `prompt`,
the queue, bars and input. Name your own with `ui.region(name, node)`; names must
be unique on the screen. If you build your own prompt, wrap it in
`ui.region("prompt", group)`, so completions and notices find it.

`anchor = "popup"` fits above a region, or below one at the top of the screen.
While a region is missing, a non-modal overlay hides. A popup can follow a window
instead with `fallback = smelt.prompt.win`, and a modal falls back to the screen.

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

If you rebuild the layout from a function, create the split once and call
`split:layout(first, second)` inside it, so the user's size is kept.

Pass `key = "my_view"` to remember that size across sessions. Users can then set it as they do
for smelt's own views, with [`smelt.settings.splits`](../customize/settings.md#split-sizes).
`size` is only the default.

### Frames

`smelt.ui.frame(body, { border = "single", padding = 1, title = "details" })` puts a
border, a title and padding around any part of a layout.

A title span with an `id` is a button, so tabs can live in the border. Pressing
one fires the framed window's `press` event with `title = id`:

```lua
local tabs = smelt.ui.frame(smelt.ui.leaf(list), {
  border = { all = "Comment" },
  title = { { text = " Files ", id = "files" }, { text = " Log ", id = "log" } },
})
list:on("press", function(event)
  if event.title then show(event.title) end
end)
```

### Resize and move focus

| Keys                               | Call                                                | Does                       |
| ---------------------------------- | --------------------------------------------------- | -------------------------- |
| `Ctrl+W` then `>` `<` `+` `-`      | `win:resize("width", 4)`, `win:resize("height", 1)` | Resize the nearest split   |
| `Ctrl+W` then `=`                  | `win:equalize()`                                    | Make the splits even       |
| `Ctrl+W` then `h` `j` `k` `l`      | `smelt.win.move_focus("left")`                      | Go to the window that way  |
| `Ctrl+W` then `w` / `W` or `p`     | `smelt.win.move_focus("next")`                      | Next / previous window     |

`smelt.win.current()` returns the focused window. To use your own keys, remove the
built-in ones first:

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

Inspect mounted windows, rectangles, focus and scopes with `ui.windows()`.
Use `smelt.keymap.list({ scope = name })` to inspect a scope's bindings.

## Styles

Marks, styled text, window backgrounds, titles, bars and paint all take the same
style: the name of a theme group, or a [`smelt.Style`](../reference/api/types.md#smeltstyle)
table. A table can start from a group with `hl_group` and override parts of it:

```lua
local style = { hl_group = "Comment", fg = "#88bbff", underline = true }
local buf = smelt.buf.new()
buf:set_lines({ { { text = "info", style = style } } })
local win = smelt.win.new(buf, { style = style, surface = "inert" })
```

| Color              | Example                              |
| ------------------ | ------------------------------------ |
| RGB                | `{ 136, 187, 255 }` or `"#88bbff"`   |
| Terminal color     | `0` to `255`, `"red"`, `"darkblue"`  |
| Theme group        | `"SmeltAccent"`                      |
| Terminal's default | `false`                              |

A window styled by group name follows theme changes. One styled by a table keeps
the colors it had when you set it. `smelt.style.merge(base, patch)` combines two
styles, and `smelt.style.resolve(style)` returns the current colors.

To change the groups themselves, see [Themes](../customize/appearance.md#themes).

## Window events and marks

To decorate a window you did not make, listen to its events and draw marks in a
namespace of your own:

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

Your editor checks event names and `mark` options. An unknown option raises an
error and changes nothing.

## Open a file

`smelt.editor` opens a file in smelt's own viewer and editor, so your plugin needs none:

```lua
local editor = require("smelt.editor")
editor.open("src/main.rs", { line = 42, column = 5 })
```

| Option                | Description                                                                                        |
| --------------------- | -------------------------------------------------------------------------------------------------- |
| `line`, `column`      | Where to put the cursor, from 1                                                                    |
| `mode`                | `"view"` or `"edit"`. By default, the [`editor`](../customize/settings.md#editor) setting decides. |
| `placement = "right"` | Pin it next to the conversation                                                                    |
| `focus = false`       | Keep typing in the prompt                                                                          |
| `autosave = true`     | Save after a pause and on close                                                                    |

`editor.pinned()` returns the pinned file, with `:focused()`, `:dirty()` and `:close()`.

## Programs in windows

`smelt.program.open` runs a program over the session, such as an editor or a file manager.
The session keeps working behind it. A `/lazygit` command:

```lua
smelt.cmd.register("lazygit", function()
  smelt.program.open({ "lazygit" }, { keep = "never" })
end, { description = "open lazygit" })
```

- The first item is the program and the rest are its arguments. For shell syntax, run
  `{ "sh", "-c", "make 2>&1 | less" }`.
- The page closes when the program ends, but stays open to read if it failed or left text on
  the screen. `keep = "failed"` keeps it for failures only, and `keep = "never"` never does.
- `on_close` is a function that gets how the program ended, such as `{ code = 0 }`.

The program gets every key, Esc and Ctrl+C included. `Ctrl+\ Ctrl+N` browses its output
like any other text, and `i` goes back to typing. While you type, only keys bound in mode
`"t"` reach smelt:

```lua
smelt.keymap.set("t", "<C-g>", "browse", { scope = "program" })
```

To place the window yourself, use `smelt.program.new`. This keeps a log in the corner, and
the name keeps it running across `/reload`:

```lua
local function show_log()
  local log = smelt.program.new({ "tail", "-f", "server.log" }, { name = "log" })
  smelt.overlay.new({
    name = "log", title = "server log", border = "single", modal = false,
    anchor = "dock_right", width = 60, height = 12, layout = smelt.ui.leaf(log:win()),
  })
end

-- No program can start while the config first loads.
if not pcall(show_log) then smelt.events.on("ready", show_log) end
```

Closing the window ends its program, and smelt asks before it quits while one runs. Programs
need Linux or macOS. See [`smelt.program`](../reference/api/program.md) for the handle and
its events.

## Text editors

A window with `surface = "editable_text"` edits text as the prompt does, with undo
and Vim. Each edit fires `text_changed`, and Enter outside Vim's Insert mode fires
`submit`. A note kept in a file:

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

`:q` in Vim closes the overlay. A modal one also closes on Esc and Ctrl+C. Set
`gutter = "line_numbers"` for line numbers.

## Large read-only views

For big files and diffs, use `win:document()`. It loads only the rows on screen:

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

- `smelt.document.file(path)` reads a file with syntax colors; show its
  `file:document()`. When stepping through many files inside `smelt.spawn`, pass
  `{ browse = true }` to read them in the background.
- `smelt.document.text(text)` makes a document from plain text, and
  `smelt.diff.parse(patch)` from a patch.
- Several windows can show one document, each with its own scroll and cursor.
  `win:document(nil)` brings the buffer back.
- [`smelt.git.stage`](../reference/api/git.md#smeltgitstage) stages or unstages the
  selected files or hunks. Load a new `smelt.git.diff()` to show the result.

## Build a viewer

`/diff`, `/files` and `/search` share these modules, and your plugin can use them to look and act the same:

| Module                       | What it gives you                                                                  |
| ---------------------------- | ---------------------------------------------------------------------------------- |
| `smelt.surface`              | The overlay, or the whole terminal for a shell command, with title, caption, hints |
| `smelt.chrome.header`        | A title or view tabs, the shown project, timed messages and yes/no questions       |
| `smelt.widgets.projects`     | Which attached project is shown, and switching between them                        |
| `smelt.widgets.panes`        | Resizable splits, two panes that become one on a narrow screen, and row clicks     |
| `smelt.widgets.file_preview` | Previews of the selected file, with its neighbors loaded in advance                |

```lua
local Header = require("smelt.chrome.header")
local Projects = require("smelt.widgets.projects")
local Surface = require("smelt.surface")
local panes = require("smelt.widgets.panes")

local surface = Surface.new("notes", false)
local projects = Projects.new(smelt.workspace.projects(), {
  changed = function() surface:invalidate() end,
})
Header.new(surface, {
  title = "notes", projects = projects,
  hints = function() return { panes.KEYS } end,
})
local rows = smelt.buf.new()
rows:set_lines({ "one", "two" })
local list = smelt.win.new(rows, { surface = "readonly_text" })
local detail = smelt.win.new(smelt.buf.new(), { surface = "readonly_text" })
local pair = panes.pair(surface, "notes", { size = 30, min_first = 20, min_second = 30 })
local function layout()
  local first, second = smelt.ui.leaf(list), smelt.ui.leaf(detail)
  return pair:layout(first, second, first)
end
surface:overlay({ layout = layout() })
-- One pane or two, as the width allows.
list:on("resized", function()
  if pair:measure() then surface:set_layout(layout()) end
end)
list:focus()
```

The [changed files](../gallery/index.md) plugin in the gallery is a small example,
and [`/diff`](https://github.com/leonardcser/smelt/tree/main/runtime/lua/smelt/diff_viewer)
the complete one.
