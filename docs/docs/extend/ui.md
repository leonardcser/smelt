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

Mount the layout in an overlay or dialog, or place it in the main screen.
Pickers add selection and filtering to these building blocks. All UI operations
here require the terminal interface. Waiting for a dialog or picker result with
`:wait()` must run in a [coroutine](async.md#where-you-can-wait).

Line-number gutters use at least four digit columns. Unnumbered content reserves
no line-number space.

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

| Anchor                                | Placement                                                                            |
| ------------------------------------- | ------------------------------------------------------------------------------------ |
| `dock_bottom` (default)               | Docked above the statusline                                                          |
| `dock_top`, `dock_left`, `dock_right` | Docked to that edge (statusline row stays reserved)                                  |
| `center`                              | Centered on screen                                                                   |
| `screen_at`                           | Absolute; pair with `corner`, `row`, `col`                                           |
| `win`                                 | Attached to another window; pair with `target`, `attach`, `row_offset`, `col_offset` |

**Size**: `width` and `height` are fixed; `max_width` and `max_height` shrink to
fit up to a cap. Don't set both fixed and max on one axis. Values are a number of
cells, a percentage string like `"50%"`, or `"fill"`.

## Dialogs

A dialog docks in place of the prompt and keeps the transcript visible.
`smelt.dialog.new(spec)` opens one at once and returns a `smelt.dialog.Dialog`;
`dialog:wait()` yields until a callback calls `dialog:resolve(value)` and
returns that value, or `nil` when the user dismisses the dialog.

`spec.panels` stacks the body: each entry is `{ win_or_node, height? }`, a window
or a `smelt.ui` node. Build the windows with these constructors:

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

```lua
smelt.spawn(function()
  local choices = smelt.dialog.menu({ "Keep", "Discard" })
  local picked = smelt.dialog.new({
    title = "unsaved notes",
    panels = {
      { smelt.ui.text({ markdown = "You have **unsaved** notes." }) },
      { choices:win() },
    },
    focus = choices:win(),
  }):wait()
  if picked then smelt.log.info("chose " .. picked.item.label) end
end)
```

A menu resolves its dialog with `{ index, item }` by default; pass
`on_submit(dialog, choice)` to map the choice yourself. `spec.on_submit(dialog,
event)` runs on Enter in any panel, and `spec.on_dismiss(dialog)` on Esc (it
closes the dialog by default). Wrap a panel in `smelt.ui.frame` for a border or
title. Inside a window's own `win:key(...)` callback, `smelt.dialog.current()`
returns the open dialog. The bundled dialogs in
[`runtime/lua/smelt/dialogs/`](https://github.com/leonardcser/smelt/tree/main/runtime/lua/smelt/dialogs)
(`confirm`, `resume`, `rewind`) are the reference implementations.

For a read-only viewer that closes on `q` or `?`, use the `"dialog.viewer"`
scope:

```lua
smelt.dialog.new({
  title = "notes",
  max_height = "50%",
  panels = { { smelt.ui.text({ text = "read only", interactive = true }) } },
  scope = "dialog.viewer",
})
```

Dialog height is either `height = "N%"` (fixed) or `max_height = "N%"` (shrink
to fit, capped). With neither, the dialog fits its content. Setting both is an
error. All sizes, including integer cell counts, describe the complete view with
its chrome, just like overlay sizes.

### Extend a layout

Use [`smelt.ui.source`](../reference/api/ui.md#smeltuisource) to add a panel or
replace an existing one. `ui.slots()` lists targets by `name`, with their
supported `options`, whether they are `structural` and whether they are a
viewer `destination`. `ui.sources("usage")` lists the panels shared by
`/usage` and `/cost`. Use `ui.declare` to list all possible default panels
in `/ui`. Each `ui.slot` can mount a subset without changing that list:

```lua
local ui = smelt.ui
local target = ui.declare("my_view", {
  host = "viewer", panels = { "summary", "details" },
})
```

`ui.windows()` returns mounted windows with their handles, rectangles, focus,
owner and scopes. Use `smelt.keymap.list({ scope = name })` to inspect the
bindings for those scopes. None of these calls invoke panel factories.

```lua
local ui = smelt.ui
ui.source("stats", "heading", function()
  return smelt.ui.text({ text = "My dashboard" })
end, { order = 5 })
```

Return fresh windows or layouts. Return `nil` to fall back, or wrap `ctx.next()`
to keep earlier customizations and the original panel. A wrapper inherits the
selected panel's `height` and `order` unless it explicitly overrides them.
`ui.remove(target, name)` hides a panel until you remove the returned handle.

Set `name` on dialogs and pickers to accept panels. Picker sources can use
`ctx.on_select` to follow the selection. In an overlay or main layout, add
`{ ui.slot("myplugin.footer"), height = "fit" }` to a `vbox`. Empty slots
collapse.

### Rearrange a built-in

Run `/ui` to inspect targets, their source layers and possible parts even
before opening a feature. Check for optional parts such as a picker header
before using them. A slot stacks panels. A layout instead gives you
existing nodes to arrange. This moves the `/files` preview to the left, with
input above the results. The command still manages filtering, selection and
opening the selected file.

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

`search` has the same parts. `resume` also offers a header, input, list and
preview. Both list and input must remain in the layout. `ctx.data.width` is
the current host width in cells. To replace the preview in any of these, put `p.extra` in
its place and register a panel under `files.preview`, `search.preview` or
`resume.preview`. Use `ctx.on_select` there. Return `nil` from a layout
source to keep the previous layout, for example on narrow screens.

`diff` and `subagents` offer `list` and `preview` even when the default shows
only one. Check `ctx.data.width`, `ctx.data.compact` and `ctx.data.focus` to
choose a layout. Keep the active control when only one pane is showing.
`usage.provider` provides `report` and `actions`. An `output` panel gets the original output
as `ctx.data`; `messages`, `session` and `context` pass log entries, session
info and the context breakdown respectively.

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

A viewer is an optional dialog. Pick where it opens without replacing the
command or creating a second copy of its data. A screen slot participates in
the main layout, unlike an overlay anchored to an edge.

```lua
local ui = smelt.ui
local rule = ui.configure("stats", { placement = "screen.right" })
ui.configure("messages", { placement = "center", width = "70%", height = "40%" })
ui.configure("help", { placement = "docked" })
-- rule:remove() restores the previous placement on the next open.
```

For your own optional displays use `smelt.ui.show` with a name and panel
factories. Required interactions use `smelt.dialog.new` and stay modal.
`ui.configure` also sets `width` and `height` for `/files`, `/search`,
`/resume`, `/diff` and `/subagents`. Standalone tools still fill the terminal.
Resolve the same preferences in a custom host with
`ui.presentation(name, { width = "85%", height = "75%" })`. Use `host` in
`ui.declare` or the third argument to `ui.composer` to advertise a `viewer`
(placement and size), `overlay` (size) or `picker` (window settings). For a
custom host, pass the supported keys instead, for example `{ "width" }`.
Named rules reject unsupported options on declared targets. Wildcard rules
apply only to the options each host supports. For a custom destination, call
`ui.declare("my.sidebar", { destination = true })` and place `ui.slot("my.sidebar")`
in your screen layout. Ordinary slots such as `files.preview` are not destinations.
A screen viewer does not take focus. Its panels update with screen sources:
adding or replacing one panel keeps its siblings mounted. Two viewers can
include the same slot, such as a shared footer, without sharing windows.
Opening a viewer again replaces only that instance.
Find it with `smelt.dialog.current("stats")` to focus a leaf or close the viewer.
The no-argument form still returns the top modal dialog.

Use the same source mechanism to rearrange existing nodes. Structural sources
borrow nodes from the host. Use slots for additional windows or subscriptions.

```lua
local ui = smelt.ui
ui.source("dialog", "frame", function(ctx)
  if ctx.data.name ~= "help" then return end
  return ui.frame(ctx.parts.body, {
    border = "rounded", title = ctx.data.title, padding = 1,
  })
end)
```

Both docked and centered dialogs expose `ctx.parts.body` at two stages.
The `body` stage receives the original layout. The `frame` stage receives
what the `body` stage returned. Keep every body window in the result.
For a borderless dialog, return `ctx.parts.body` from the `frame` stage.
Use `win:configure`, buffer styling and list row renderers to
style the windows themselves. `smelt.ui.text` and `smelt.dialog.menu` are
ordinary Lua functions too: they can be wrapped to configure the windows they
create without copying their behavior.

## Layouts and resizable splits

Compose windows with `smelt.ui.hbox`, `vbox` and `leaf` nodes.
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
`screen.left`, `screen.right`, `diff`, `agent_view`, `file_finder` and `resume`:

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
the pane under the overlay.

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

A dialog with one panel and no `height` on it uses that panel as its whole
body, so a composed layout fills the dialog.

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
`prompt` and their before/after slots, or just `dialog` during a docked
interaction. Keep the active dialog exactly once. Use `ctx.next()` to wrap
the whole stage, optionally passing adjusted `ctx.data` for smaller dimensions:

```lua
smelt.ui.source("screen", "center", function(ctx)
  return smelt.ui.frame(ctx.next(), { border = "rounded" })
end)
```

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
`:q`. Pass `gutter = "line_numbers"` to the window to number its lines.

## Large read-only views

For big read-only content, give a window a document instead of filling a buffer
with every line. Only the visible rows are materialized, so a million-line diff
stays responsive.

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

## Pickers

`smelt.picker.new(spec)` asks the user to choose one item. Items are strings or
`{ label, description, prefix_style, search_terms }` records. With `placement =
"prompt_docked"` the prompt filters them using `smelt.fuzzy.rank`. It opens at
once and returns a `smelt.picker.Picker`; `picker:wait()` returns
`{ index, item, action }`, or `nil` when dismissed.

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

Set defaults for a named picker (or `"*"` for all pickers). The window is
configured when it actually opens, even if a provider takes time to load.
Window settings merge by property: this keeps the padding for `model` while
overriding just its style. A style is replaced as a whole.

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
  if ctx.data.name ~= "model" then return ctx.next() end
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

The existing controller still owns selection, filtering, async providers and
accept/dismiss handling. Do not rewrite its backing buffer: the native picker
materializes rows as its view scrolls. `picker:win()` is `nil` while a
provider's first rows load.

For a different picker frontend, put an input and a list in a dialog. The
list's `render(item)` returns a `{ text, marks }` or `{ spans }` row, and
`smelt.list.nav` drives it from the input:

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
