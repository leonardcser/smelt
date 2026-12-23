-- `smelt.extend`: the one way to wrap or replace what smelt does at a named
-- point. Bundled code declares a point with `__smelt_internal.extension_point`
-- and calls the function it returns, which runs the current chain.

local Registry = require("smelt.ui.registry")

--- What `smelt.extend` can wrap. Lists take part by name, as `"list.<name>"`.
---@alias smelt.ExtensionPoint "permissions.check"|"confirm.open"|"dialog.defer"|"theme.tint_groups"|"transcript.root"|"transcript.group"|"transcript.group_header"|"transcript.group_preview"|"transcript.tool_preview"|"transcript.tool"|"transcript.tool_header"|"transcript.tool_header_content"|"transcript.user"|"transcript.user_content"|"transcript.assistant"|"transcript.thinking"|"transcript.exec"|"transcript.mode"|"transcript.delivery"|"transcript.compacted"|"transcript.compaction_preview"|"transcript.code"|"transcript.unknown"|string
local POINTS = {}
for _, name in ipairs(__smelt_internal.literals("smelt.ExtensionPoint")) do POINTS[name] = true end

local chains, on_change = {}, {}

-- The extensions of `point`, first registered first.
local function chain(point)
  if not chains[point] then
    chains[point] = Registry.new(function()
      if on_change[point] then on_change[point]() end
    end)
  end
  return chains[point]
end
__smelt_internal.extensions = chain

-- Declare `point` with its default `base`. Returns the function that runs its
-- extensions around `base`. `changed` is called when they change.
function __smelt_internal.extension_point(point, base, changed)
  assert(POINTS[point], point)
  local composed
  local function compose()
    composed = base
    for _, entry in ipairs(chain(point)) do
      local next, fn = composed, entry.fn
      composed = function(...) return fn(next, ...) end
    end
  end
  compose()
  on_change[point] = function()
    compose()
    if changed then changed() end
  end
  return function(...) return composed(...) end
end

--- Wrap or replace what smelt does at `point`. `fn` gets `next`, the behavior
--- it covers, and the arguments of the point. Call `next` with them to keep that
--- behavior, or return without calling it to replace it. Later extensions run
--- first. Reusing a `name` at a point replaces that extension, in its place,
--- until the returned `Reg` is removed.
---
--- | Point | Arguments | Returns |
--- | --- | --- | --- |
--- | `permissions.check` | `call: smelt.permissions.Call` | `"allow"`, `"ask"` or `"deny"` |
--- | `confirm.open` | `request: smelt.confirm.Request` | the blocking dialog it opened |
--- | `dialog.defer` | | `true` to postpone a question or approval |
--- | `theme.tint_groups` | `color` | `table<string, smelt.Style>` |
--- | `transcript.<part>` | `block: smelt.transcript.Block, ctx: smelt.transcript.Context` | `smelt.layout.Node` |
--- | `list.<name>` | `item, width` | `smelt.list.Row`, or nil to keep the previous row |
---
--- Extensions of UI points are kept but never run without a terminal UI.
---@type fun(point: smelt.ExtensionPoint, name: string, fn: fun(next: function, ...: any): any): smelt.Reg
function smelt.extend(point, name, fn)
  if not (POINTS[point] or type(point) == "string" and point:match("^list%..")) then
    error("smelt.extend: unknown point `" .. tostring(point) .. "`", 2)
  end
  if type(name) ~= "string" or name == "" then error("smelt.extend: name must be a non-empty string", 2) end
  if type(fn) ~= "function" then error("smelt.extend: expected a function", 2) end
  return chain(point):add({ name = name, fn = fn })
end
