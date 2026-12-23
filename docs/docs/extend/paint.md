---
title: "Paint and screen effects"
description: "Draw custom cells, animate views and apply screen effects from a smelt Lua plugin."
---

# Paint and screen effects

Draw single cells when styled text is not enough:

- `smelt.paint.new(fn, opts)` draws a rectangle in a [layout or overlay](ui.md).
- `smelt.paint.frame(fn, opts)` changes the finished screen, as an effect.

Both call `fn(slice, ctx)`, with cells counted from the top left. See the
[API reference](../reference/api/paint.md) for all options.

## Draw cells

The slice holds what is below the paint. Read it with `get`, and write with `set`,
`put_str` or `fill`:

```lua
local label = smelt.paint.new(function(slice)
  slice:put_str(0, 0, "ready", "SmeltAccent")
end, { name = "myplugin.label" })

smelt.overlay.new({
  layout = smelt.ui.leaf(label, { size = { 5, 1 } }),
})
```

A slice only works during the call. Keep cells for later with `snapshot()`, and draw them
with `blit(snapshot, x, y)`. See [`Slice`](../reference/api/paint.md#smeltpaintslice) for
everything it can do.

[Styles](ui.md#styles) work in two ways:

- `set`, `put_str` and `fill` replace the style. Only a missing `bg` keeps the old one.
- `patch_style` and `map` keep all you leave out. Use `false` to clear something.

## Recolor the screen

`recolor` calls a function for each color on the screen, with red, green and blue from 0 to
255 and `"fg"` or `"bg"`. Return the new color, or `nil` to keep it:

```lua
local warm = smelt.paint.frame(function(slice)
  slice:recolor(function(r, g, b) return r, g * 0.85, b * 0.6 end)
end, { name = "myplugin.nightshift" })

-- warm:remove() stops the effect.
```

- The terminal's own background and text color stay, unless you pass
  `{ defaults = true }`.
- `smelt.theme.rgb(color, layer)` returns any color or theme group as `{ r, g, b }`, to
  blend with. `nil` is the terminal's default.
- Effects run by their `order`, lowest first. The default is 0.

## Animate only while needed

A paint redraws when something below it changes. Call `handle:invalidate()` when your own
state does. To animate, ask for the next frame in the callback, and stop asking when done:

```lua
local fx
fx = smelt.paint.frame(function(slice, ctx)
  -- Draw using ctx.now_ms.
  if still_moving then fx:invalidate_after(16) end
end)
```

Use `ctx.now_ms` for the time. [`Ctx`](../reference/api/paint.md#smeltpaintctx) also has the
position on screen, the size of the terminal, the focus and the cursor. The bundled
`/donut` is a complete example.

## React to changed content

With `history = true`, a frame effect also gets:

| Field         | Description                                                                           |
| ------------- | ------------------------------------------------------------------------------------- |
| `ctx.prev`    | The previous screen, before effects. Missing on the first frame.                      |
| `ctx.scrolls` | What scrolled, as `{ win, x, y, width, height, dy }`. Row `y` was at `y + dy` before. |
| `ctx.damage`  | What changed other than by scrolling, as `{ x, y, width, height }`, one row each      |

`smelt.transcript.visible_blocks()` tells which block is where, and whether it is
streaming. Together, they find new text:

```lua
-- Fresh ink: highlight newly streamed text.
smelt.paint.frame(function(slice, ctx)
  for _, block in ipairs(smelt.transcript.visible_blocks()) do
    if block.streaming and block.rect then
      for _, d in ipairs(ctx.damage) do
        if d.y >= block.rect.y and d.y < block.rect.y + block.rect.height then
          slice:patch_style(d.x, d.y, d.width, 1, {
            fg = { 255, 236, 170 }, bold = true,
          })
        end
      end
    end
  end
end, { name = "myplugin.freshink", history = true })
```

## Handle the pointer

Listen with `handle:on(event, fn)`. Positions are relative to the paint:

| Event                      | Description                                                                           |
| -------------------------- | ------------------------------------------------------------------------------------- |
| `press`, `drag`, `release` | Has `button`, and for a press `clicks` (1, 2 or 3). A drag goes on outside the paint. |
| `enter`, `move`, `leave`   | The pointer moves without a button                                                    |
| `wheel`                    | Has `{ x, y, dx, dy, ctrl }`. Positive is right or down.                              |

```lua
local hot = false
local button = smelt.paint.new(function(slice)
  slice:put_str(0, 0, " run ", { reverse = hot })
end, { name = "myplugin.button" })
button:on("enter", function() hot = true end)
button:on("leave", function() hot = false end)
button:on("press", function(ev) smelt.notify.info("clicked at " .. ev.x) end)
```

With `pointer = true`, a paint redraws as the pointer moves and gets `ctx.pointer`.

An effect that moves cells must also say where they came from, so clicks still hit the
right thing. For a screen that is upside down:

```lua
map_pointer = function(x, y, _, height) return x, height - 1 - y end
```

Also call `slice:set_cursor(x, y)` with the new position of the cursor.
