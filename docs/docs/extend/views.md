---
title: "Built-in views"
description: "Add panels to smelt's own views, rearrange them and replace dialogs, notices, pickers and the command line from Lua."
---

# Built-in views

Change what smelt already shows, from one more panel to a whole new approval
dialog. Everything here goes in `init.lua` or a plugin and needs the terminal UI.

| To...                                   | Use                                                       |
| --------------------------------------- | --------------------------------------------------------- |
| Add a panel to the main screen          | [`ui.source("screen.right", ...)`](#the-main-screen)      |
| Add or replace a panel in a view        | [`ui.source("stats", ...)`](#add-or-replace-a-panel)      |
| Move the parts of a view                | [`ui.source("files", "root", ...)`](#rearrange-a-view)    |
| Open a view somewhere else              | [`ui.configure`](#place-a-view)                           |
| Change the rows of a list               | [`smelt.extend("list.<name>", ...)`](#change-list-rows)   |
| Replace a dialog, notice or input       | [Replace a built-in](#replace-a-built-in)                 |

For bars, see [Bars and prompt layout](bars.md), and for the conversation,
[Transcript rendering](transcript.md).

## The main screen

Add a panel to the main screen by naming a place:

| Place                                      | Where                                                |
| ------------------------------------------ | ---------------------------------------------------- |
| `screen.left`, `screen.right`              | A sidebar the user can drag, from 60 columns         |
| `screen.top`, `screen.bottom`              | A row over the full width                            |
| `transcript.before`, `transcript.after`    | Above or below the conversation                      |
| `prompt.before`, `prompt.after`            | Above or below the prompt                            |

```lua
local ui = smelt.ui
ui.source("screen.right", "notes", function()
  return ui.text({ text = "Project notes" })
end, { height = "fill" })
```

Panels in one place stack by `order`, each with its own `height`.

To rearrange the screen, replace its `root` (everything), `body` (between the bars)
or `center` (inside the sidebars). It runs on every resize, so create windows
outside it. This moves the statusline above the body:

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

`ctx.rows` has the heights to give the bars and the prompt. `body` has the parts
`left`, `center` and `right`, and `center` has `transcript` and `prompt`. While a
dialog is open, `center` has `transcript` and `dialog`: keep the dialog exactly
once. This puts it beside the conversation on wide screens:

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

`ctx.next()` returns the default, so you can wrap it:

```lua
smelt.ui.source("screen", "center", function(ctx)
  return smelt.ui.frame(ctx.next(), { border = "rounded" })
end)
```

## Add or replace a panel

Views are made of named panels. Run `/ui` to see them, or call `ui.slots()` and
`ui.sources("usage")`. Use [`ui.source`](../reference/api/ui.md#smeltuisource) to add or replace one:

```lua
local ui = smelt.ui
ui.source("stats", "heading", function()
  return ui.text({ text = "my dashboard" })
end, { order = 5 })
```

Return a fresh window or layout, `nil` to fall back, or wrap `ctx.next()` to
keep the previous panel, height and order. `ui.remove(target, name)` hides
a panel until you remove the returned handle.

The `skills`, `mcp` and `messages` views have `entries` and `preview` panels and a
footer such as `skills.footer`. A panel can follow the selection. This replaces
only the preview:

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

## Rearrange a view

To move the parts of a view around, return a layout of `ctx.parts` from its `root`.
This puts the `/files` preview on the left. Filtering, selection and Enter stay
the same:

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

## Place a view

`ui.configure` sets where a view opens:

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

A view placed on the screen opens without taking focus. `smelt.dialog.current("stats")`
finds it by name.

To change the frame around dialogs, wrap the body:

```lua
local ui = smelt.ui
ui.source("dialog", "frame", function(ctx)
  if ctx.data.name ~= "help" then return end
  return ui.frame(ctx.parts.body, {
    border = "rounded", title = ctx.data.title, padding = 1,
  })
end)
```

Return just `ctx.parts.body` for a dialog without a frame. `ctx.parts.header` and
`ctx.parts.footer` are there too.

## Change list rows

Extend `list.<name>` with [`smelt.extend`](../reference/api/index_smelt.md#smeltextend) to
change the rows of a built-in list. Navigation, search and previews stay the same. This shows the
session slug instead of its age in `/resume` when there is room:

```lua
smelt.extend("list.resume", "my.slug", function(next, session, width)
  local row = next(session, width)
  for i, cell in ipairs(row.cells or {}) do
    if cell.name == "age" and session.slug and width >= 80 then
      row.cells[i] = { name = "slug", text = session.slug, style = "Comment" }
    end
  end
  return row
end)
```

`list.resume` is the list, and `my.slug` a name of your own. Later extensions wrap earlier
ones, so call `next` to keep their work.

## Change a picker

`ui.configure` also styles pickers, all of them with `"*"` or one by name:

```lua
smelt.ui.configure("*", { window = { pad_left = 2 } })
smelt.ui.configure("model", {
  window = { style = { bg = "#112233" } },
})
```

To rearrange a picker, return its parts in another order. This puts the header of
`/model` beside the list and binds another key:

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

`require("smelt.widgets.file_row").picker` draws the file rows of `@`, path
completion and `/files`. Wrap it to change them all.

## Replace a built-in

### The approval dialog

Extend `confirm.open`, which gets a `request`, to ask for permission your own way:

1. Read `request:info()`: `handle_id`, tool name, arguments, access, path and scope.
   `request:preview(width)` returns the preview in a buffer, or `nil`.
2. Open a modal with `blocks_agent = true` before you return.
3. Call `request:resolve(decision, message)` from it and close it. Decisions are
   `"yes"`, `"no"`, `"session"` and, only with a scope, `"session_path"`.
4. Also close it on `confirm_resolved` with the same `handle_id`: a mode change can
   settle the request first. Remove that subscription in `on_close`.

A request can be resolved once, only from its own modal, and not in its first moment,
so a stray key cannot answer. An error, no modal or closing without a choice denies
the call.

### Notices

Every notice fires a `notice` event, and the built-in toasts only listen to it.
Remove them to show notices your own way. `/messages` still lists them all. This
shows the latest one for three seconds at the top of the screen:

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

See [`smelt.notify`](../reference/api/notify.md) for the other fields of the event.

### The image preview

To replace the picture shown above an image label in the prompt, call
`smelt.prompt.attachment_preview:remove()` and watch the `prompt_attachment` signal.
It has the `row` and `col` of the caret, counted from 0, and is `nil` when the caret
is not on a label. Find the image by its `image:key()` in
`smelt.prompt.attachments()`, then show `image:fit(48, 12, "bottom"):buffer()` in an
`inert` window. `fit` can return `nil`.

### The command line and search

`smelt.cmd.command_line:remove()` removes the command line and its keys: `:`, `/`,
`?`, `n`, `N`, `*` and `#`. In your own, call `smelt.cmd.ex(text)` after
closing the input, and start a search **before** moving focus into it. This is a
forward search at the top of the screen:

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

`smelt.vim.repeat_search()` goes to the next match, `smelt.vim.search_word()` searches
for the word under the cursor, and `smelt.vim.clear_search()` drops the highlights.

## Let others change your view

Name your dialogs and pickers, and they accept panels too. For a view of your own,
declare its panels and mount them with `ui.slot`:

```lua
local ui = smelt.ui
local target = ui.declare("my_view", {
  host = "viewer", panels = { "summary", "details" },
})
```

`host` says which options `ui.configure` accepts for your view:

| Host        | Options                                     |
| ----------- | ------------------------------------------- |
| `"viewer"`  | `placement`, `width`, `height`              |
| `"overlay"` | `width`, `height`                           |
| `"picker"`  | `window`                                    |
| Custom      | List the supported keys, e.g. `{ "width" }` |

A sidebar can host views: declare it with `ui.declare("my.sidebar", { destination = true })`
and put `ui.slot("my.sidebar")` in your layout.

`ui.selection()` shares the selected item with the panels:

```lua
local ui = smelt.ui
local on_select, select_item = ui.selection()
local preview = ui.slot("myplugin.preview", { on_select = on_select })
list:win():on("cursor_moved", function() select_item(list:selected()) end)
select_item(list:selected())
```

Add `{ preview, height = "fit" }` to a `vbox` to show the slot. An empty one takes no
room.

To let others rearrange it too, declare a composer once and call it with the parts:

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
