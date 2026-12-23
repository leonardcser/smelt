---
title: "Completions and suggestions"
description: "Add rows to the completion picker, suggest prompts as ghost text and find file references from a smelt Lua plugin."
---

# Completions and suggestions

Help the user type: add completions, show ghost text and mark the prompt. For a
ready-made plugin, see [Autocomplete](bundled-plugins.md#autocomplete).

## Extend a completion picker

Add your own rows to path completion on `Tab`. Return the text to replace and the
rows:

```lua
local reg = smelt.prompt.extend_completer("path", {
  candidates = function(before)
    if before == "doc." then
      return { prefix = before, items = { { label = "doc.md" } } }
    end
  end,
})
-- Later: reg:remove()
```

To reorder the `@file` results, extend `file` with `rank(items, query)` and
sort the list in place. A completer of your own with `matches` and a `name` can be
extended the same way.

## Suggest text

A source proposes ghost text as the user types. smelt has some ready:

```lua
local sources = require("smelt.completers.sources")
local reg = smelt.prompt.register_inline_completer(sources.references({ kinds = { "path" } }))
-- reg:remove() also stops refreshes and removes picker extensions.
```

For a source of your own, register a `function(text, cursor)`. Return the whole new
prompt as `{ text = ... }`, or `nil` to try the next source. It may wait. If its
results also change while nobody types, register `{ inline, attach }`: `attach(invalidate)`
calls `invalidate()` when they do, and returns a `smelt.Reg` for cleanup.

To suggest something once, call `smelt.prompt.suggest`:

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

`Tab` accepts it, `Ctrl+Right` accepts `partial`, and `Esc` dismisses it. `text` is
always the whole prompt. A new suggestion replaces the last one. In a source, `partial` can
also be a `function(before, after)`. It gets the suggested text on both sides of the cursor,
and runs again as the user types into the suggestion.

## Mark the prompt

`smelt.prompt.mark(ns, start, opts)` styles a range of the prompt or shows extra text
in it. Marks move with edits, and the cursor and copies skip their text.

## Find references

`smelt.text.references` finds paths and links in text, without checking that they
exist:

```lua
local refs = smelt.text.references("See `src/main.rs:42`", { format = "markdown" })
assert(refs[1].path == "src/main.rs" and refs[1].line == 42)
```

[`smelt.transcript.references`](../reference/api/transcript.md#smelttranscriptreferences)
searches the conversation. It looks at the agent's text unless you name other
sources:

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
