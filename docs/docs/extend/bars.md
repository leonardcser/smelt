---
title: "Bars and prompt layout"
description: "Customize statuslines, prompt bars and transcript jump pills with reusable sources or layout views."
---

# Bars and prompt layout

The statusline and the bars around the prompt work the same way: each shows items from
named **sources**. Add your own source, move or remove one, or draw the whole bar.

| Bar                   | Position                                                   | Built-in sources                                                                                                                 |
| --------------------- | ---------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------- |
| `smelt.statusline`    | Bottom of the screen                                       | `slug`, `vim_mode`, `mode`, `tps`, `procs`, `agents`, `permission`, `keymap`, `vim_pending`, `perf`, `notice`, `hints`, `cursor` |
| `smelt.headerline`    | Above the transcript                                       | `goal`                                                                                                                           |
| `smelt.prompt.aux`    | Between transcript and prompt; notifications float over it | `tip`                                                                                                                            |
| `smelt.prompt.queue`  | Above the prompt, one row per queued message               | `stash`, `queued`                                                                                                                |
| `smelt.prompt.top`    | Rule above the input                                       | `pause`, `indicator`, `elapsed`, `retry`, `background`, `model`, `reasoning`, `tokens`, `cost`                                   |
| `smelt.prompt.bottom` | Rule below the input                                       | None                                                                                                                             |

## Add, wrap or move a source

A source returns an item or a list of items. When space is short, items with a low
priority go first. This one gets its own row:

```lua
smelt.statusline:add("cwd", function()
  return { text = smelt.os.cwd(), row = 2, style = "Comment" }
end)
```

The same name replaces a source, `remove(name)` removes one and `clear()` all of them.
`builtin(name)` returns a built-in source, for example to move it:

```lua
local top = smelt.prompt.top
smelt.statusline:add("model", top:builtin("model"))
top:remove("model")
```

To change only some of what a source shows, wrap it and keep its `signals`:

```lua
local fallback = smelt.prompt.top:builtin("indicator")
smelt.prompt.top:add("indicator", {
  signals = fallback.signals,
  render = function(ctx)
    if smelt.signal.get("work_state") ~= "working" then
      return fallback.render(ctx)
    end
    return { text = "thinking", style = "SmeltAccent", priority = 1 }
  end,
})
```

A bar redraws when:

- one of the source's `signals` changes. `{ name, project }` compares only
  `project(value)`;
- you call `bar:invalidate()`, for state of your own;
- the time given to `ctx.invalidate_after(ms)` is over, for animations.

`ctx.width` is the width of the bar, and `ctx.rows` the rows left when there are too few.
See [`Item`](../reference/api/bar.md#smeltbaritem) for what an item can have, such as
`runs`, `row` and `align_right`, and [`Bar`](../reference/api/bar.md#smeltbarbar) for all
methods.

### Reasoning label

The `reasoning` source animates once when you pick a level listed in `animate`:

```lua
smelt.prompt.top:add("reasoning", smelt.reasoning.source({
  animate = { "persistent" },
  duration_ms = 900,
  width = 3, -- highlight width in terminal cells
  highlight = "SmeltReasonHighlight",
  styles = { persistent = "SmeltReasonPersistent" },
}))
```

Use `animate = false` for no motion. See
[`reasoning.source`](../reference/api/reasoning.md#smeltreasoningsource).

## Change the look

```lua
smelt.statusline:configure({ separator = " | " })
smelt.prompt.bottom:configure({ rule = "╌", rule_style = "Comment" })
```

`layout = "strip"` fills the row, and `"rule"` draws a line around the items.
`visible = false` hides the bar. `reset(key)` brings back one default and `reset()` all of
them. See [`Config`](../reference/api/bar.md#smeltbarconfig) for every option.

## Reshape the prompt

The prompt and its bars are windows, as `smelt.prompt.win` and `bar.win`. A hidden bar has
none. This makes the prompt one filled block:

```lua
local prompt = smelt.prompt
prompt.win:configure({ style = "SmeltUserBg" })
for _, bar in ipairs({ prompt.top, prompt.bottom }) do
  bar:configure({ layout = "strip", bg = "SmeltUserBg" })
  bar.win:configure({ pad_left = 1, pad_right = 1 })
end
```

For a marker before the input, leave room for it with `pad_left`:

```lua
smelt.prompt.win:configure({
  pad_left = 2,
  prefix = { first = "> ", style = "SmeltAccent" },
})
```

`prefix.rest` is the marker of the other rows.

For a prompt of one row, hide the top and bottom bars and move their sources to the
statusline. The top bar is also what you drag to resize the prompt. Use another window for
that with `smelt.prompt.set_resize_handle(win, true)`.

## Replace a bar with a layout

When items are not enough, `set_view` takes a function that returns a
[layout](ui.md#layouts-and-resizable-splits). Create its windows and paints inside the
function, so the bar cleans them up:

```lua
smelt.statusline:set_view(function(ctx)
  local paint = smelt.paint.new(function(slice, frame)
    for x = 0, slice:width() - 1 do
      local hue = (x * 4 + frame.now_ms // 20) % 256
      slice:set(x, 0, " ", { bg = { hue, 80, 255 - hue } })
    end
    ctx.invalidate_after(33)
  end)
  return smelt.ui.leaf(paint, { size = { 0, 1 } })
end)
```

A paint needs a `size`, while a window measures its content. `set_view(nil)` brings the
sources back. See [Paint](paint.md) for drawing.

## Create a bar

Give it a name, and put `bar:node()` in the main layout:

```lua
local tabs = smelt.bar.new({ name = "tabs", bg = "SmeltStatusBg", min_rows = 0 })
tabs:add("sessions", function() return { text = " main " } end)

smelt.ui.source("screen", "body", function(ctx)
  return smelt.ui.vbox({
    { tabs:node(), height = tabs:rows() },
    { ctx.next(), height = "fill" },
  })
end)
```

See [`Opts`](../reference/api/bar.md#smeltbaropts) for all options. To place the prompt
in a layout of your own, use `smelt.prompt.node({ input_rows, max_rows })`.

## Jump pills

The two buttons over the transcript that jump to the last message and to the end are bars
too, `smelt.transcript.pills.top` and `.bottom`, with one source, `label`:

```lua
local bottom = smelt.transcript.pills.bottom
bottom:add("label", function() return { text = " ↓ latest " } end)
bottom:configure({ style = {
  fg = "SmeltAccent", bg = "SmeltScrollPillBg", bold = true,
} })
```

In a view of your own, `ctx.state` has `{ label, target, view }`:

```lua
smelt.transcript.pills.top:set_view(function(ctx)
  local paint = smelt.paint.new(function(slice)
    slice:put_str(0, 0, " ↑ " .. ctx.state.label, "SmeltAccent")
  end)
  return smelt.ui.leaf(paint, { size = { 40, 1 } })
end)
```

To hide both, disable the bundled `scroll_pills` plugin. An overlay at the top can set
`reserve = true`, so jumps do not land under it.
