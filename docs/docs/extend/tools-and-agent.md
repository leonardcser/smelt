---
title: "Tools and provider hooks"
description: "Give the smelt coding agent new tools, change the built-in ones and rewrite model responses from Lua."
---

# Tools and provider hooks

Give the agent new tools, change the built-in ones, or see each response before the
agent acts on it.

## Add a tool

Only `name` and `execute` are required.
[`ToolDef`](../reference/api/tools.md#smelttoolstooldef) lists every field.

```lua
smelt.tools.register({
  name        = "present_plan",
  description = "Present a plan for review.",
  modes       = { "plan" },
  parameters  = {
    type = "object",
    properties = {
      title = { type = "string", description = "Short plan title" },
      plan = { type = "string", description = "Plan in Markdown" },
    },
    required = { "title", "plan" },
  },
  access = "read",
  summary = function(args) return args.title end,
  execute = function(args) return args.plan end,
})
```

`execute` returns a string, or `{ content, is_error }`. It may wait, so it can
[ask the user](dialogs.md#ask-from-a-tool), run a process or call an MCP tool with
`smelt.tools.call("name", args)`.
See [Tasks and I/O](async.md).

[Transcript rendering](transcript.md#tool-display) changes how its calls look.

## Show work that goes on

A call can change what it shows at any time, also after it returned. This one deploys in
the background and shows the last line of the output:

```lua
execute = function(args, ctx)
  local job = smelt.process.spawn_bg("./deploy.sh")
  smelt.process.follow(job, {
    on_lines = function(lines)
      smelt.tools.set_display_state(ctx.invocation_id, { step = lines[#lines] })
    end,
  })
  return { content = "deploying", metadata = { background = true, background_id = job } }
end,
```

Its [display](transcript.md#tool-display) reads `tool.display_state.step`. Every UI gets
the state at once, and it is saved the next time the session saves.

## Say what a tool may touch

`access` tells the [permission policy](../reference/permissions.md) what a call may
do: `"read"`, `"write"` (the default) or `"full"`, or a function `access(args, mode)`.
`paths` lists the files it reads or changes, so smelt can check them against the
[path rules](../reference/permissions.md#path-rules):

```lua
  access = "write",
  paths = function(args) return { args.path } end,
```

A `"write"` tool without `paths`, or with a path outside the workspace, needs full
access.

Commands a call starts with `smelt.process` run in its
[sandbox](../reference/permissions.md#the-sandbox). For a helper you trust, pass
`sandbox = false` to `smelt.process.run`.

## Change a built-in tool

`smelt.tools.get(name)` returns a copy of a tool. Change it and register it again:

```lua
local read = smelt.tools.get("read_file")
local run = read.execute
read.execute = function(args, ctx)
  local result = run(args, ctx)
  smelt.log.info("read " .. args.path)
  return result
end
smelt.tools.register(read)
```

To replace one entirely, register your own with the same name. `:remove()` on what `register`
returns brings the earlier one back. To cancel calls that take too long, add a
[`watchdog`](../reference/api/tools.md#smelttoolswatchdog).

[smelt's own tools](https://github.com/leonardcser/smelt/tree/main/runtime/lua/smelt/tools)
are good examples.

## See or change responses

A response hook gets each complete response, and can return another one:

```lua
smelt.engine.on_response(function(message)
  -- inspect, or return a replacement assistant message
end)
```

The message you return is what is shown, saved and acted on. Without its tool calls,
the turn ends. Several hooks run in the order they were registered.

To only follow the text as it arrives, listen to the
`stream_delta` event, which only the session has. The
[engine reference](../reference/api/engine.md) has the options.
