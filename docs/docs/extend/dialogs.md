---
title: "Dialogs and pickers"
description: "Ask questions, show views and let users pick from a list in a smelt Lua plugin."
---

# Dialogs and pickers

All of this runs in the terminal UI. A tool runs in the
[session](index.md#the-session-and-its-uis), and [asks from there](#ask-from-a-tool).

## Dialogs

| To...                                                      | Use                                       |
| ---------------------------------------------------------- | ----------------------------------------- |
| Open a modal immediately                                   | `smelt.dialog.new(spec)`                  |
| Ask a question without interrupting typing or another view | `smelt.ui.request(function(ask) ... end)` |
| Let users choose where a named view opens                  | `smelt.ui.show(spec)`                     |

Tasks should use `ui.request`: a stray keystroke cannot answer it. Each
`ask(spec)` waits for an answer. Call it again for another page.

```lua
local choice = smelt.ui.request(function(ask)
  local menu = smelt.dialog.menu({ "save draft", "publish" })
  return ask({ title = "next step", panels = { { menu:win() } } })
end)
```

`spec.panels` stacks windows or [layouts](ui.md#layouts-and-resizable-splits) as
`{ win_or_node, height? }`. One panel without a height fills the dialog.

| Constructor                      | Window                                                       |
| -------------------------------- | ------------------------------------------------------------ |
| `smelt.ui.text(opts)`            | Read-only `text`, `markdown`, styled `lines` or a live `buf` |
| `smelt.dialog.menu(items, opts)` | Numbered choices; `menu:win()` is the window                 |
| `smelt.input.new(opts)`          | Single-line text input; `input:win()` is the window          |
| `smelt.list.new(opts)`           | Filterable list of any items; `list:win()` is the window     |

To load rows in the background, pass `ui.text` a function: `lines = function() ... end`.
For small charts, use `ui.progress(ratio)`, `ui.meters(rows)` and
`ui.sparkline(values)`.

### Ask from a tool

A tool, or anything else in the session, asks with a name and plain data. The dialog of that name
opens in every UI that shows the session, and the first answer closes them all:

```lua
smelt.question.on("deploy.target", function(data)
  return smelt.ui.request(function(ask)
    local menu = smelt.dialog.menu(data.targets)
    local picked = ask({ title = "deploy where?", panels = { { menu:win() } } })
    return picked and data.targets[picked.index]
  end)
end)

smelt.tools.register({
  name = "deploy",
  description = "Deploy the current branch.",
  execute = function()
    local target = smelt.question.ask("deploy.target", { targets = { "staging", "production" } })
    if not target then return { content = "The user cancelled.", is_error = true } end
    return "Deployed to " .. target
  end,
})
```

- `ask` returns `nil` when the user dismisses the question. It waits while no UI is there, unless
  the session is `unattended`.
- The answer is plain data too. A UI that has no dialog of that name can still show the data, so
  put all it needs to be understood in there.

### Get the answer

`dialog:wait()` returns what you pass to `dialog:resolve(value)`, or `nil` when the
user dismisses the dialog. Call it from a [coroutine](async.md#where-you-can-wait).
A menu resolves to `{ index, item }`.

- `spec.on_submit(dialog, event)` runs on Enter in any panel.
- `spec.on_dismiss(dialog)` runs on Esc, Ctrl+C or a click outside.
- `scope = "dialog.view"` makes `q` close a read-only view. `"dialog.viewer"` also
  adds `?` for the keys.

### Size and place

A dialog with `height = "fit"` or a `max_height` docks at the prompt. Others fill the
workspace and leave the bars visible. Users can drag the top edge, unless you set
`resizable = false`. `placement = "page"` gives a short dialog the full height too.

### Open details

`dialog:detail(spec)` opens a page over a list, and Esc goes back to the same row.
Give it new windows. For live updates, return a timer from `on_show`: it stops
while the page is hidden.

### Show hints

Hints show on the statusline while the dialog has focus. Name an action to show
the user's own key for it, or write a pair for a gesture:

```lua
smelt.dialog.new({
  title = "notes", kind = "view", scope = "dialog.view",
  hints = { { action = "close", label = "back" }, { "drag", "select" } },
  panels = { { smelt.ui.text({ text = "Read me", interactive = true }) } },
})
```

`title`, `context` and `hints` can also be functions.

### When the agent may interrupt

The agent has one dialog open at a time. Other questions and permission prompts, also from
subagents, wait until you answer it.

Questions and permission prompts wait while you type. While you have a draft, they
open after 1.5 seconds without a key. To change that, extend `dialog.defer`,
which returns true to wait. This one waits for a pause even when the prompt is empty:

```lua
smelt.extend("dialog.defer", "my.pause", function()
  local idle = smelt.terminal.key_idle_ms()
  return idle ~= nil and idle < 2000
end)
```

smelt calls it often, so keep it cheap. Dialogs, viewers and pickers you opened
keep the focus either way.

## Pickers

`smelt.picker.new(spec)` opens a list to pick from. Items are strings or
`{ label, description, current, search_terms }`. `picker:wait()` returns
`{ index, item, action }`, or `nil` when dismissed:

```lua
smelt.spawn(function()
  local choice = smelt.picker.new({
    items = { "first", "second", "third" },
    placement = "prompt_docked",
  }):wait()
  if choice then smelt.log.info("picked " .. choice.item) end
end)
```

- With `placement = "prompt_docked"`, the user types in the prompt to filter. Words,
  prefixes and initials match, so `rp` finds `resume-picker`. Dismissing it brings
  the draft back.
- `current = true` marks an item with a check.
- `rank` orders the items yourself.
- `render(item)` changes how an item looks. Filters and callbacks still get the
  original.
- `picker:selected()`, `picker:move(1)` and `picker:submit()` drive an open picker.

`smelt.cmd.register_picker(name, spec)` adds a slash command that opens one.

If you borrow the prompt for a picker of your own, call
`local lock = smelt.prompt.acquire()` and `local restore = smelt.prompt.save_draft()`
first. Call `restore()` on cancel, and `lock:remove()` in every case.

## Lists

When a picker is not enough, put an input and a list in a dialog. `render(item, width)`
returns a row with `text`, `spans` or `cells`. `smelt.list.nav` moves the list
from the input:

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

Give the list a `name` and return `cells` from `render`, and others can
[change its rows](views.md#change-list-rows). Cells with a width `w` come first, and
`flex = true` cells share the rest. `min` hides a cell on narrow screens, and `max`
caps its width.

### Many rows

A list only renders the rows near the screen, and may render one again, so keep
`render` free of side effects. A filter still looks at every item. For a huge
source, pass a table with `__len` and `__index` and no filter.

For a view of your own, draw only the rows smelt asks for. The range includes both
ends, and buffer rows count from its start:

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
