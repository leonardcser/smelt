---
title: "Transcript rendering"
description: "Customize tool display, compose semantic transcript content and group related blocks with Lua."
---

# Transcript rendering

Change how the conversation looks. This is separate from what [tools do](tools-and-agent.md).
Pick the smallest change that fits:

| To...                                       | Use                                                                        |
| ------------------------------------------- | -------------------------------------------------------------------------- |
| Set what is folded, without code            | [Transcript settings](../customize/settings.md#transcript)                 |
| Change how the calls of one tool look       | [`transcript.register_tool`](#tool-display)                                |
| Hide, move or add something in tool headers | [`transcript.header`](#header-sources)                                     |
| Change or replace a part of a block         | [`smelt.extend`](#renderer-parts)                                          |
| Show several blocks as one                  | [`transcript.groups.register`](#transcript-groups)                         |

All of these return [`smelt.layout`](../reference/api/layout.md) nodes, which describe text.
They are not the `smelt.ui` layouts of [windows](ui.md).

## Tool display

Set the title, the body or the folded view of a tool. The rest, such as the marker and the
timings, stays:

```lua
smelt.transcript.register_tool("present_plan", {
  title = function(tool, ctx)
    return tool.args.title or "plan"
  end,
  body = function(tool, ctx)
    return smelt.layout.markdown(tool.args.plan or "")
  end,
  compact = function(tool, ctx)
    return tool.args.plan_path
  end,
})
```

To draw the whole call yourself, with its status and timings, use `render` instead:

```lua
smelt.transcript.register_tool("present_plan", {
  render = function(tool, ctx)
    return smelt.layout.vbox({
      smelt.layout.text("plan: " .. (tool.args.title or "untitled")),
      smelt.layout.markdown(tool.args.plan or ""),
    })
  end,
})
```

## Header sources

`smelt.transcript.header` works like a statusline around the tool summary.
Hide a source without reserving its space or running its timer:

```lua
local header = smelt.transcript.header
header:remove("timestamp") -- keep timestamps on user messages
header:remove("duration")
header:remove("description", { tool = "bash" }) -- includes folded groups
```

| Section      | Built-in sources        | Placement                                                     |
| ------------ | ----------------------- | ------------------------------------------------------------- |
| `above`      | `description`           | Above the header, or at the right in a wide folded group      |
| `marker`     | `marker`                | Status symbol outside `tool_header_content`                   |
| `prefix`     | `label`                 | Tool name, with matching continuation indent                  |
| `tail`       | `more`, `suffix`        | Folded line count and pending metadata, kept when text is cut |
| `annotation` |                         | Beside the summary                                            |
| `right`      | `duration`, `timestamp` | Right-aligned metadata                                        |

In the `condensed` preset, the `above` text of a collapsed call replaces its summary. It sits
outside `tool_header` and `tool_preview`, so a part of your own keeps it.

`add` replaces a source by name. Return a string, a span, a list of spans,
or `nil` to skip it. The header adds spacing. A tool-specific source wins over
one with the same name registered globally. `reg:remove()` restores the previous
registration. For example, show descriptions only in expanded calls:

```lua
local header = smelt.transcript.header
local describe = header:builtin("description")
local reg = header:add("description", function(ctx)
  if ctx.view_state == "expanded" then return describe(ctx) end
end, { tool = "bash" })
```

To build your own, start with the summary alone. Sources in each section
appear in numeric `order`, then registration order. New names default to
`annotation`. Built-in names retain their default section and order.

```lua
local header = smelt.transcript.header
header:clear()
header:add("marker", header:builtin("marker"))
header:add("name", function(ctx)
  return { text = ctx.block.name .. ":", style = "SmeltAccent" }
end, { section = "prefix" })
header:add("more", header:builtin("more"))
header:add("duration", header:builtin("duration"))
```

`ctx.block` is the tool or group. In a folded group's list, `ctx.preview` is
true and `ctx.block` is the bounded child. These rows omit the marker and
built-in timings. `ctx.refresh_after(ms)` schedules a refresh for live sources.
A tool presentation can supply `description(tool)` for the line above the header
and `fold_summary = true` for the hidden line count. Set `preview_syntax` to
highlight the plain-text summary in folded groups. Header changes do not change
the permission dialog. For a different layout, replace a renderer part below.

## Renderer parts

Each block is drawn in named parts, such as `"user"`, `"thinking"` or `"tool_header"`. See
[`RendererPart`](../reference/api/transcript.md#smelttranscriptrendererpart) for all of them.
The `root` part is the whole block.

- `smelt.extend("transcript.<part>", name, fn)` changes a part. `fn(next, block, ctx)` returns
  the new one. Call `next(block, ctx)` for what it showed before, or leave it out to replace it.
- `smelt.transcript.render_part(part, block, ctx)` draws a part as it currently is, to use in yours.

The content of a part is separate from what is around it. `tool_header_content` has the tool
name, the summary and the timings, and `tool_header` adds the marker. This changes only the
marker:

```lua
local transcript, layout = smelt.transcript, smelt.layout

local marker = smelt.extend("transcript.tool_header", "my.tool-marker", function(_, tool, ctx)
  local content = transcript.render_part("tool_header_content", tool, ctx)
  return layout.row_prefix(content, {
    first = { { text = "◆ ", style = "SmeltAccent", selectable = false } },
    rest = { { text = "  ", selectable = false } },
  })
end)

-- marker:remove() brings the old one back.
```

For no marker at all, return `content` as it is. Changes to `tool_header` also apply to the
headers of groups.

In the same way, `user_content` is your message without its panel and timestamp. This puts it
in a bubble:

```lua
local transcript, layout = smelt.transcript, smelt.layout
smelt.extend("transcript.user", "my.user", function(_, block, ctx)
  local content = transcript.render_part("user_content", block, ctx)
  return layout.panel(content, { style = "SmeltUserBg", padding = 1 })
end)
```

- The last one you register runs first. A name only counts within its part.
- The same name again replaces the earlier one, until you `:remove()` it.
- To add to a part, call `next`. Calling `render_part` on the part you extend never ends.

### Redraw after a change

smelt redraws when you register or remove any of this. If what you draw depends on state of
your own, call `smelt.transcript.invalidate_renderer()` after changing it.

## Transcript groups

Related blocks next to each other can show as one group. The conversation itself does not
change. The built-in groups are:

- `edit`: `edit_file`, `write_file`, `edit_notebook`. Off except in the `condensed` preset.
- `execute`: `bash`, `stop_process`
- `explore`: `read_file`, `grep`, `glob`, `outline`, `find_symbol`
- `lsp`: `inspect_symbol`, `inspect_symbol_at`, `find_definition`, `find_references`, `diagnostics`
- `web`: `web_search`, `web_fetch`

To fold or turn off a group, use the [settings](../customize/settings.md#transcript). For a
group of your own, say which blocks belong to it, and draw the `group` part:

```lua
local transcript, layout = smelt.transcript, smelt.layout
transcript.groups.register({
  name = "cargo-test-batch",
  min = 2,
  default_view = "collapsed",
  selector = {
    kind = "tool",
    name = "bash",
    terminal = true,
    fields = { ["args.description"] = "Run cargo tests" },
  },
})

smelt.extend("transcript.group", "my.cargo-test-batch", function(next, node, ctx)
  if node.name ~= "cargo-test-batch" then return next(node, ctx) end
  local summary = layout.text("ran " .. tostring(node.child_count) .. " test commands")
  if ctx.view_state ~= "expanded" then return summary end
  return layout.vbox({ summary, layout.group_children() })
end)
```

To start a new group when a value changes, add `bucket = "args.package"` or a list of
fields. See the [group reference](../reference/api/transcript_groups.md) for every selector.

### Customize folded groups

A folded group has a `group_header`, with the count, the time and the failures, and a
`group_preview`, the short list below. Unfolded, it shows its blocks as usual. Change only the
part you need. This shows the full tool headers instead of the short list:

```lua
local transcript, layout = smelt.transcript, smelt.layout
transcript.groups.register({
  name = "execute", min = 2, default_view = "collapsed",
  selector = { kind = "tool", names = { "bash", "stop_process" } },
})
smelt.extend("transcript.group_preview", "shell.headers", function(next, group, ctx)
  if group.group_kind ~= "execute" then return next(group, ctx) end
  return layout.group_children({ part = "tool_header" })
end)
```

To keep the list and change its rows, use `tool_preview`. It gets a short
[`GroupChild`](../reference/api/transcript.md#smelttranscriptgroupchild), not the full tool
block. `ctx.group` is the group, and `ctx.width` the room left. The default list shows up to
five calls: the latest three, then earlier ones that failed, then the most recent others.

```lua
smelt.extend("transcript.tool_preview", "shell.process", function(next, child, ctx)
  if child.name ~= "stop_process" then return next(child, ctx) end
  return layout.text("process: " .. (child.summary_text or ""))
end)
```

For a list of your own, go through `group.tools`. `group.children` also has the blocks that are
not tools, such as thinking. A group has `errors`, `denied`, `status`, `background_state` and
`called_at_ms` too. Return `layout.empty()` to hide a part.

### Group across other blocks

A group ends at the first block that does not belong to it. With `through`, it can go on over
others, such as thinking. They only join between two matching blocks, and do not count for
`min`:

```lua
smelt.transcript.groups.register({
  name = "execute",
  default_view = "collapsed",
  selector = { kind = "tool", names = { "bash", "stop_process" } },
  through = { { kind = "thinking" } },
})
```

Hidden blocks, such as thinking in the [condensed preset](../customize/settings.md#transcript),
never end a group.
