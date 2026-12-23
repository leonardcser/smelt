---
title: "Recipes"
description: "Copy-paste smelt configs for common goals: a cautious or hands-off agent, a quieter interface, a shorter transcript and rules for one repository."
---

# Recipes

Copy these into [`init.lua`](index.md#your-config).

## Run with extra caution

Start in Plan mode, and deny full access outside Yolo mode without asking.

```lua
smelt.settings.defaults = { mode = "plan" }
smelt.settings.remember = { mode = false } -- always start in plan, not the last mode

smelt.extend("permissions.check", "my.policy", function(next, call)
  if call.access == "full" and call.mode.name ~= "yolo" then return "deny" end
  return next(call)
end)
```

Without a [sandbox](../reference/permissions.md#the-sandbox), this denies every shell
command.

## Let the agent work on its own

Start in Write mode, open a second project, get a notification when a turn ends, and
still be asked before a `git push`:

```lua
smelt.settings.defaults = { mode = "write" }
smelt.settings.notifications = { turn_end = true }
smelt.permissions.paths({ ["~/dev/shared-lib"] = "allow" })

smelt.extend("permissions.check", "my.policy", function(next, call)
  local command = call.tool == "bash" and call.args.command or ""
  if command:find("git push", 1, true) then return "ask" end
  return next(call)
end)
```

## Quiet the interface

Hide the counters, tips and suggested messages.

```lua
smelt.settings.show_tps = false
smelt.settings.show_tokens = false
smelt.settings.show_cost = false
smelt.settings.show_slug = false
smelt.settings.show_tips = false
smelt.settings.show_prediction = false
```

## Condense the transcript

One line per tool call, no thinking, and related calls folded into groups.
Commands show as their description. Press `Enter` on a group or call in the
transcript to unfold it.

```lua
smelt.settings.transcript.preset = "condensed"
```

=== "Condensed"

    <figure class="term term--keys" style="--cols: 100; --rows: 32" data-replay="../../assets/replays/transcript-condensed.json" aria-label="A turn that reads code, edits two files and runs three commands, shown as three groups of one-line calls" markdown="0"><pre class="term__screen" aria-hidden="true"></pre></figure>

=== "Default"

    <figure class="term term--keys" style="--cols: 100; --rows: 32" data-replay="../../assets/replays/transcript-default.json" aria-label="The same turn in the default transcript, with diffs, command output and thinking" markdown="0"><pre class="term__screen" aria-hidden="true"></pre></figure>

Use `"full"` instead to expand thinking and command output. See
[Transcript](settings.md#transcript) to adjust a preset.

For one group per run of any tools, use a single group with
`selector = { kind = "tool" }`. See [Transcript groups](../extend/transcript.md#transcript-groups).

## Set rules for one repository

Put them in `.smelt/init.lua` in the project, and run `/trust` there.

```lua
-- .smelt/init.lua
smelt.settings.show_tips = false

-- Let the test suite write build output without asking in read mode.
smelt.extend("permissions.check", "my.policy", function(next, call)
  local command = call.tool == "bash" and call.args.command or ""
  if call.access == "write" and command:match("^cargo test") then return "allow" end
  return next(call)
end)
```

For conventions the agent should follow, use an [`AGENTS.md`](agent.md#instructions).
