---
title: "Transcript rendering"
description: "Customize tool display, compose semantic transcript content and group related blocks with Lua."
---

# Transcript rendering

Transcript presentation is separate from [tool execution](tools-and-agent.md).
Use the smallest change that fits:

| Goal                                | API                                |
| ----------------------------------- | ---------------------------------- |
| Change a header component           | `smelt.transcript.header`          |
| Change one tool's title or body     | `smelt.transcript.register_tool`   |
| Replace a block or semantic part    | `smelt.transcript.set_renderer`    |
| Wrap a renderer                     | `smelt.transcript.extend_renderer` |
| Render a part's current composition | `smelt.transcript.render_part`     |
| Group adjacent related blocks       | `smelt.transcript.groups.register` |

These renderers return `smelt.layout` nodes, not the `smelt.ui` window
trees used by [dialogs and overlays](ui.md). See the
[transcript reference](../reference/api/transcript.md) for signatures.

## Tool display

Register focused callbacks to keep the default marker, timings and body layout:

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

Use `render` instead of these callbacks only when replacing the complete tool
view, including status and timings:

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

In the `condensed` preset, the `above` text of a collapsed call replaces its
summary instead.

The `above` text sits outside `tool_header` and `tool_preview`, so a custom part
keeps it. `add` replaces a source by name. Return a string, a span, a list of spans,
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

`set_renderer` and `extend_renderer` target the root block
renderer by default. Pass `part` to change a stage such as `"user"`, `"thinking"`
or `"tool_header"`. Tool header changes also apply to grouped tool headers.
See [`RendererOptions`](../reference/api/types.md#smelttranscriptrendereroptions)
for supported part names.

`render_part(name, block, ctx)` uses the current composition, including later
middleware.

Semantic content is separate from chrome. `tool_header_content` keeps the tool
name, provider namespace, summary, duration, timestamps and row limits. Add a
custom marker without rebuilding that content:

```lua
local transcript, layout = smelt.transcript, smelt.layout

local chrome = transcript.extend_renderer("my.tool-marker", function(_, tool, ctx)
  local content = transcript.render_part("tool_header_content", tool, ctx)
  return layout.row_prefix(content, {
    first = { { text = "◆ ", style = "SmeltAccent", selectable = false } },
    rest = { { text = "  ", selectable = false } },
  })
end, { part = "tool_header" })

-- chrome:remove() removes this override.
```

To omit the marker, set the header renderer to its content renderer:

```lua
local transcript = smelt.transcript
transcript.set_renderer(function(block, ctx)
  return transcript.render_part("tool_header_content", block, ctx)
end, { part = "tool_header" })
```

Likewise, `user_content` provides styled user text without the default panel or
timestamp. Reuse it in a bubble view:

```lua
local transcript, layout = smelt.transcript, smelt.layout
transcript.set_renderer(function(block, ctx)
  local content = transcript.render_part("user_content", block, ctx)
  return layout.panel(content, { style = "SmeltUserBg", padding = 1 })
end, { part = "user" })
```

Middleware delegates with `next(block, ctx)`; later registrations run first.
Names are scoped to the part. Replacing a base keeps its middleware. A `Reg`
removes only its own registration, not a newer replacement with the same name.
To wrap a part, use `extend_renderer` and call `next`; a `set_renderer` that
calls `render_part` on its own part recurses.

### Invalidation

Registering, replacing or removing a tool presentation, renderer part or
middleware invalidates standalone and grouped layouts. When a renderer reads
plugin state that changes later, call `smelt.transcript.invalidate_renderer()`
after the change.

## Transcript groups

History stays flat, but adjacent related blocks can display as one group.
Built-in groups are:

- `edit`: `edit_file`, `write_file`, `edit_notebook`. Off except in the `condensed` preset.
- `execute`: `bash`, `stop_process`
- `explore`: `read_file`, `grep`, `glob`, `outline`, `find_symbol`
- `lsp`: `inspect_symbol`, `inspect_symbol_at`, `find_definition`, `find_references`, `diagnostics`
- `web`: `web_search`, `web_fetch`

Use [transcript settings](../customize/settings.md#transcript) to set default
fold states or disable a group. For a custom group, register a declarative
selector and a renderer for the `group` part:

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

transcript.extend_renderer("my.cargo-test-batch", function(next, node, ctx)
  if node.name ~= "cargo-test-batch" then return next(node, ctx) end
  local summary = layout.text("ran " .. tostring(node.child_count) .. " test commands")
  if ctx.view_state ~= "expanded" then return summary end
  return layout.vbox({ summary, layout.group_children() })
end, { part = "group" })
```

Selectors let smelt plan groups without calling Lua for every block. Add
`bucket = "args.package"` or a list of fields to split adjacent runs by value.
See the [group reference](../reference/api/transcript_groups.md).

### Customize folded groups

The default `group` renderer stacks `group_header` and `group_preview` when
folded. Expanding shows the original children instead. Override just the part
you need: `next` returns the **whole** default for that part. For example, keep
the count, timestamp and failure indicators but replace the compact list with
live tool headers:

```lua
local transcript, layout = smelt.transcript, smelt.layout
transcript.groups.register({
  name = "execute", min = 2, default_view = "collapsed",
  selector = { kind = "tool", names = { "bash", "stop_process" } },
})
transcript.extend_renderer("shell.headers", function(next, group, ctx)
  if group.group_kind ~= "execute" then return next(group, ctx) end
  return layout.group_children({ part = "tool_header" })
end, { part = "group_preview" })
```

To keep the default list instead, customize `tool_preview`. It receives bounded
`GroupChild` metadata, not the full tool block. `ctx.group` is its parent and
`ctx.width` excludes the list indent. The default list shows the last five
calls, fitting labels to one row and highlighting shell commands.

```lua
transcript.extend_renderer("shell.process", function(next, child, ctx)
  if child.name ~= "stop_process" then return next(child, ctx) end
  return layout.text("process: " .. (child.summary_text or ""))
end, { part = "tool_preview" })
```

For custom lists, iterate `group.tools` in order. Unlike `group.children`, it
excludes non-tool blocks such as thinking. Group parts share `errors`, `denied`,
`status`, `background_state` and `called_at_ms`. Return `layout.empty()` to hide
a part, or use `transcript.render_part("group_header", group, ctx)` to reuse
just the header in your own composition.

### Group across other blocks

A run stops at the first block its selector does not match. `through` lists
selectors for blocks it may pass, such as thinking. They join only between
matching blocks and do not count toward `min`:

```lua
smelt.transcript.groups.register({
  name = "execute",
  default_view = "collapsed",
  selector = { kind = "tool", names = { "bash", "stop_process" } },
  through = { { kind = "thinking" } },
})
```

Every group also runs through blocks whose view state is `"hidden"`, such as
thinking in the [condensed preset](../customize/settings.md#transcript).
