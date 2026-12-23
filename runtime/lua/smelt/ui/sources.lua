-- A slot belongs to the layout that mounts it, not to its name. Two overlays
-- can show the same slot without sharing windows, subscriptions or focus.
local ui, internal = smelt.ui, __smelt_internal.ui
local Registry = require("smelt.ui.registry")
local groups = {}

local catalog = Registry.slots

smelt.signal.on("model", function() ui.invalidate() end)

local function check_name(name)
  assert(type(name) == "string" and name ~= "", "expected a non-empty UI source or slot name")
end

function internal.has_sources(target)
  return groups[target] ~= nil
end

--- A panel factory runs synchronously once per mount. Create fresh leaves and
--- start asynchronous work with smelt.spawn. Registrations belong to the view
--- and are removed on failure, fallback or teardown. Structural sources
--- instead compose existing leaves and slots on each layout pass.
--- Screen panels that read `ctx.provider` or `ctx.model` during construction
--- remount on model changes. Other panels keep their state.
---@class smelt.ui.SourceContext
---@field name string Target slot name.
---@field source? string Name of the source or structural stage being built.
---@field provider? string Configured provider name of the active model.
---@field model? string Active model name.
---@field data? any Host data supplied to the slot or composer.
---@field parts? table<string, smelt.ui.Node> Borrowed nodes of a structural source, keyed by role.
---@field rows? table<string, integer> Precomputed heights for parts measured by the host.
---@field next fun(data?: any): smelt.ui.Node? Delegate to earlier sources and the default. The first call determines the data and result for this invocation.
---@field on_select? fun(fn: fun(item: any)): smelt.Reg Subscribe to selection changes, including nil for no match. Pickers and browsers pass the selected item, files.preview and search.preview pass a path record, and resume.preview passes the session.

local function register(target, name, fn, opts)
  check_name(target)
  local stages = catalog[target] and catalog[target].stages
  if stages then
    assert(stages[name], "unknown " .. target .. " stage: " .. tostring(name))
    assert(fn and not (opts and (opts.order or opts.height)), target .. " stages are structural, not panels")
  elseif opts and opts.height ~= nil then
    internal.check_height(opts.height)
  end
  if not groups[target] then
    groups[target] = Registry.new(function()
      if #groups[target] == 0 then groups[target] = nil end
      ui.invalidate()
    end)
  end
  return groups[target]:add({ name = name, fn = fn, order = opts and opts.order, height = opts and opts.height })
end

---@class smelt.ui.SourceOpts
---@field order? number Position among the panels.
---@field height? integer|string A `vbox` constraint.

--- Add or replace a panel. Panels sort by `order`, then registration time.
--- Built-ins use 10, 20, ...; new names go last. Wrapping `ctx.next()` inherits
--- order and height. Returning `nil` or raising an error falls back to the
--- previous factory.
---
--- Screen slots update on the next layout. Other slots update when their host
--- opens or replaces its layout. On `screen`, wrap or replace `root`, `body` or
--- `center` using existing nodes. `ctx.data` gives `term_w`, `term_h`,
--- `prompt_input_rows` and `dialog`. Include an active dialog exactly once.
--- Create windows, timers and subscriptions in slots.
---@type fun(target: string, name: string, fn: fun(ctx: smelt.ui.SourceContext): smelt.win.Win|smelt.ui.Node|nil, opts?: smelt.ui.SourceOpts): smelt.Reg
function smelt.ui.source(target, name, fn, opts)
  assert(type(fn) == "function", "smelt.ui.source: expected a function")
  return register(target, name, fn, __smelt_internal.options("smelt.ui.SourceOpts", opts))
end

--- Hide earlier sources and the built-in until the returned registration is removed.
---@type fun(target: string, name: string): smelt.Reg
function smelt.ui.remove(target, name)
  return register(target, name, false)
end

--- Create a selection shared by panels. Pass the first result as `on_select`
--- to a slot or dialog. Call the second with the selected item, or nil to
--- clear it. A new subscriber receives the latest value immediately.
---@type fun(): (fun(fn: fun(item: any)): smelt.Reg, fun(item: any))
function smelt.ui.selection()
  return require("smelt.ui.selection")()
end

--- A panel in a slot or dialog. Only named factories are replaceable.
---@class smelt.ui.Panel
---@field [1] smelt.win.Win|smelt.ui.Node|(fun(ctx: smelt.ui.SourceContext): smelt.win.Win|smelt.ui.Node) Use a factory so skipped panels allocate no resources.
---@field name? string Source name. Leave required controls unnamed.
---@field height? any A `ui.vbox` constraint such as `"fit"`, `"fill"` or `"grow"`. Defaults to `"fit"` except in fixed-height dialogs.

---@class smelt.ui.SlotOpts
---@field panels? smelt.ui.Panel[] Default panels.
---@field data? any Context passed to panel factories.
---@field on_select? fun(fn: fun(item: any)): smelt.Reg Selection subscription passed to panel factories as `ctx.on_select`.

--- Declare a vertical stack of contributions in a screen, overlay or dialog.
--- An empty slot takes no space in a box. Optional host panels use the same
--- named factories as dialogs.
---@type fun(target: string, opts?: smelt.ui.SlotOpts): smelt.ui.Node
function smelt.ui.slot(target, opts)
  check_name(target)
  assert(not (catalog[target] and catalog[target].stages), target .. " stages cannot be mounted as panels")
  return internal.slot_node(target, __smelt_internal.options("smelt.ui.SlotOpts", opts))
end

local function keys(t)
  local names = {}
  for name in pairs(t or {}) do names[#names + 1] = name end
  table.sort(names)
  return names
end

--- List targets and supported presentation options, including lazy layouts.
--- A destination accepts viewers via `placement`. Pending registrations may
--- appear before the host declares its capabilities.
---@type fun(): { name: string, structural: boolean, destination: boolean, options: string[] }[]
function smelt.ui.slots()
  local slots = {}
  local function add(name, slot)
    slots[#slots + 1] = { name = name, structural = slot.stages ~= nil,
      destination = slot.destination == true, options = keys(slot.options) }
  end
  for name, slot in pairs(catalog) do add(name, slot) end
  for name in pairs(groups) do if not catalog[name] then add(name, {}) end end
  table.sort(slots, function(a, b) return a.name < b.name end)
  return slots
end

local before = Registry.before

-- Snapshot registrations before invoking user code. A hide entry is a barrier
-- in the chain rather than a destructive removal of another plugin's source.
local function chains(target, panels)
  local slots, named = {}, {}
  local defaults = panels or (catalog[target] and catalog[target].names) or {}
  for i, value in ipairs(defaults) do
    local name = value
    if panels then name = value.name end
    local slot = { name = name, order = i * 10, sequence = i, builtin = true }
    if name then
      check_name(name)
      assert(not named[name], "duplicate panel name: " .. name)
      named[name] = slot
    end
    if panels then
      slot.height = value.height
      assert(value[1] ~= nil, "panel requires a window, node or factory")
      if type(value[1]) == "function" then
        slot[1] = { fn = value[1] }
      else
        assert(not name, "named panels require a factory")
        slot.content = value[1]
      end
    end
    slots[i] = slot
  end
  local group = groups[target]
  if not group then return slots end
  for _, entry in ipairs(group) do
    local slot = named[entry.name]
    if not slot then
      slot = { name = entry.name, order = math.huge, sequence = #defaults + entry.sequence, height = "fit" }
      slots[#slots + 1] = slot
    end
    local stack = group.stacks[entry.name]
    table.move(stack, 1, #stack, #slot + 1, slot)
  end
  return slots
end

--- Inspect sources in declared order without invoking any factories. `depth`
--- counts registered layers. Structural sources advertise all possible parts,
--- even before first use. Some may be absent in a specific layout.
---@type fun(target: string): { name: string, builtin: boolean, hidden: boolean, order?: number, depth: integer, structural: boolean, parts?: string[] }[]
function smelt.ui.sources(target)
  check_name(target)
  local out = {}
  for _, slot in ipairs(chains(target)) do
    if slot.name then
      local last = slot[#slot]
      local order = slot.order
      for i = #slot, 1, -1 do
        local layer = slot[i]
        if not layer.fn then break end
        if layer.order then order = layer.order; break end
      end
      local stages = catalog[target] and catalog[target].stages
      local parts = stages and stages[slot.name]
      out[#out + 1] = { name = slot.name, builtin = slot.builtin == true, hidden = last ~= nil and not last.fn,
        structural = stages ~= nil, depth = #slot,
        parts = type(parts) == "table" and { table.unpack(parts) } or nil,
        order = order ~= math.huge and order or nil, sequence = slot.sequence }
    end
  end
  table.sort(out, before)
  for _, row in ipairs(out) do row.sequence = nil end
  return out
end

local Views = require("smelt.ui.mounts")

local function as_node(content)
  local ok, node = pcall(ui.leaf, content)
  if ok then return node end
  return content
end

-- Index the live leaves, not factories or layouts. Nested delegation may
-- borrow the same leaf, so keep the innermost source that created it.
local origins = {}

--- Snapshot mounted windows, including windows outside named slots. `target`
--- and `source` identify the panel factory when present. Look up bindings for
--- each scope with `smelt.keymap.list({ scope = name })`.
---@type fun(): { win: smelt.win.Win, rect: table, focused: boolean, owner: string, scopes: string[], target?: string, source?: string }[]
function smelt.ui.windows()
  local windows = internal.mounted_windows()
  for _, row in ipairs(windows) do
    local origin = origins[tostring(row.win)]
    if origin then row.target, row.source = origin.target, origin.source end
  end
  return windows
end

local function build_view(fn, ctx)
  return internal.build_view(function()
    local content = fn(ctx)
    if content == nil then return end
    local node = as_node(content)
    if ctx.name then
      local origin = { target = ctx.name, source = ctx.source }
      for _, leaf in ipairs(ui.leaves(node)) do
        local key = tostring(leaf)
        if leaf.focus and not origins[key] then
          origins[key] = origin
          smelt.reg.new(function() if origins[key] == origin then origins[key] = nil end end)
        end
      end
    end
    return node
  end, ctx)
end

-- A wrapper may delegate with different geometry. Only compose its children
-- if it asks for them, and share them across wrappers using the same data.
local function parts_for(slot, data)
  if type(slot.parts) ~= "function" then return slot.parts end
  if not slot.nodes or slot.input ~= data then
    slot.nodes, slot.rows = slot.parts(data)
    slot.input = data
  end
  return slot.nodes, slot.rows
end

-- Views own their nested builds; a failed wrapper rolls them back. Layout
-- stages only borrow nodes, so a delegated result can also serve as fallback.
local function build(target, slot, index, active, data, on_select)
  local compose = slot.structural
  for i = index, 1, -1 do
    local entry = slot[i]
    if not entry.fn then break end
    local ctx = { name = target, source = slot.name, data = data, on_select = on_select }
    -- Track reads even in a factory that falls through. Its condition can
    -- become true on the next switch while unrelated windows stay mounted.
    setmetatable(ctx, { __index = function(_, key)
      if key == "parts" or key == "rows" then
        ctx.parts, ctx.rows = parts_for(slot, data)
        return rawget(ctx, key)
      end
      if key == "provider" or key == "model" then
        slot.model_key = smelt.signal.get("model") or false
        active = active or smelt.model.capabilities() or {}
        return active[key]
      end
    end })
    local open, delegated, previous = true, false, nil
    local inherited
    ctx.next = function(inner)
      assert(open, "next is only available during construction")
      if not delegated then
        delegated = true
        if inner == nil then inner = data end
        local node, _, metadata = build(target, slot, i - 1, active, inner, on_select)
        previous, inherited = node, metadata
      end
      return previous
    end
    local ok, node, owner = pcall(compose and internal.compose_view or build_view, entry.fn, ctx)
    open = false
    if not ok then
      smelt.notify.error("UI source " .. target .. "." .. (slot.name or slot.sequence) .. ": " .. tostring(node))
    elseif node then
      if inherited and not compose then
        return node, owner, { order = entry.order or inherited.order, height = entry.height or inherited.height }
      end
      return node, owner, entry
    end
    if compose and delegated then return previous end
  end
  return slot.default
end

local function unchanged(previous, slot, opts)
  if not previous or #previous ~= #slot then return false end
  if previous.data ~= opts.data or previous.on_select ~= opts.on_select then return false end
  if previous.model_key ~= nil and previous.model_key ~= (smelt.signal.get("model") or false) then return false end
  for i, entry in ipairs(slot) do
    local old = previous[i]
    if old.fn ~= entry.fn or old.order ~= entry.order or old.height ~= entry.height then return false end
  end
  return true
end

-- `opts` are `smelt.ui.SlotOpts`. `fixed` leaves panels without a height to
-- share the space of a fixed-height host.
function Views:panels(target, opts)
  local previous = self.previous and self.previous.slots[target]
  if self.current then
    assert(not self.current[target], "duplicate slot in retained layout: " .. target)
    self.current[target] = {}
  end
  local active
  local out = {}
  for _, slot in ipairs(chains(target, opts.panels or {})) do
    if slot.content then
      slot.content = as_node(slot.content)
    else
      local key = slot.name or slot.sequence
      local old = previous and previous[key]
      if unchanged(old, slot, opts) then
        slot.content, slot.owner, slot.override = old.content, old.owner, old.override
        slot.model_key = old.model_key
      else
        active = active or smelt.model.capabilities() or {}
        slot.content, slot.owner, slot.override = build(target, slot, #slot, active, opts.data, opts.on_select)
        if slot.owner then self[#self + 1] = slot.owner end
      end
      if self.current then
        slot.data, slot.on_select = opts.data, opts.on_select
        self.current[target][key] = slot
      end
      if slot.override then
        slot.order = slot.override.order or slot.order
        slot.height = slot.override.height or slot.height
      end
    end
    -- Cache the factory's node, not its children. Nested slots have their
    -- own registrations and can change while the parent stays mounted.
    local content = slot.content and self:expand(slot.content)
    if content then out[#out + 1] = { content, height = slot.height, order = slot.order, sequence = slot.sequence } end
  end
  if #out == 0 then return end
  if #out == 1 and not out[1].height then return out[1][1] end
  table.sort(out, before)
  local rows = {}
  for i, item in ipairs(out) do
    rows[i] = { item[1], height = item.height or (not opts.fixed and "fit" or nil) }
  end
  return ui.vbox(rows)
end

local resolving = {}
function Views:layout(target, opts)
  if not groups[target] and not (opts and opts.panels) then return end
  assert(not resolving[target], "recursive UI slot: " .. target)
  resolving[target] = true
  local ok, node = pcall(self.panels, self, target, opts or {})
  resolving[target] = nil
  if not ok then error(node, 0) end
  return node
end

function internal.retains(node, part)
  local leaves = node and ui.leaves(node) or {}
  for _, required in ipairs(ui.leaves(part)) do
    local found = false
    for _, leaf in ipairs(leaves) do if leaf == required then found = true; break end end
    if not found then return false end
  end
  return true
end

--- Inputs for one layout stage. `required` names parts whose windows must
--- stay connected, such as an input that owns keyboard navigation.
---@class smelt.ui.Composition
---@field default? smelt.ui.Node Fallback and last result of `ctx.next()`.
---@field parts? table<string, smelt.ui.Node>|fun(data: any): (table<string, smelt.ui.Node>, table<string, integer>?) Borrowed nodes, or a lazy builder returning nodes and optional row counts for the delegated data.
---@field required? string[] Parts that a replacement must keep.
---@field data? any Context passed to structural sources.

--- Declare layout stages and their possible part names at module load. Give
--- the host if it accepts presentation rules. `ui.source` wrappers can
--- rearrange `ctx.parts`, delegate with `ctx.next()` or insert slots.
---@type fun(target: string, stages: table<string, string[]>, host?: smelt.ui.Host|string[]): fun(name: string, opts: smelt.ui.Composition): smelt.ui.Node?
function smelt.ui.composer(target, stages, host)
  check_name(target)
  assert(not catalog[target], "already declared UI target: " .. target)
  local declared = {}
  for name, parts in pairs(stages) do
    check_name(name)
    declared[name] = {}
    for i, role in ipairs(parts) do
      check_name(role)
      declared[name][i] = role
    end
  end
  ui.declare(target, { panels = keys(declared), host = host })
  catalog[target].stages = declared
  return function(name, opts)
    assert(declared[name], "unknown " .. target .. " stage: " .. tostring(name))
    local stack = groups[target] and groups[target].stacks[name]
    if not stack then return opts.default end
    local slot = table.move(stack, 1, #stack, 1, {
      name = name, structural = true, parts = opts.parts, default = opts.default,
    })
    local node = build(target, slot, #slot, nil, opts.data)
    if opts.required and node ~= opts.default then
      local parts = parts_for(slot, opts.data)
      for _, role in ipairs(opts.required) do
        if not internal.retains(node, parts[role]) then
          smelt.notify.error(target .. "." .. name .. " must retain " .. role)
          return opts.default
        end
      end
    end
    return node
  end
end
