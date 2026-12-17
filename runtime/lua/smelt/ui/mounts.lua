-- A layout transaction owns new registrations until its host accepts the tree.
-- Retained slots share their old registrations until then.
local internal = __smelt_internal.ui
local Views = {}
Views.__index = Views

function internal.views(previous)
  return setmetatable({ previous = previous }, Views)
end

function Views:release()
  for i = #self, 1, -1 do self[i]:remove(); self[i] = nil end
end

-- Run `remove` when the transaction releases what it owns: on rollback, or
-- when the host of an accepted overlay closes.
function Views:own(remove)
  self[#self + 1] = { remove = remove }
end

function Views:__close()
  if not self.mounted then self:release() end
end

-- Each viewer has its own slot namespace, even when several viewers include
-- the same footer. Its stable publish callback identifies this open instance.
function internal.nested_layout(name, render, publish)
  return internal.slot_node(name, { [Views] = render, publish = publish })
end

function Views:expand(node)
  return internal.expand(node, function(target, opts)
    local render = opts and opts[Views]
    if not render then return self:layout(target, opts) end
    local previous = self.previous and self.previous.nested
    local child <close> = internal.views(previous and previous[opts.publish])
    child.current = {}
    local ok, tree, leaves = pcall(render, child)
    if not ok then
      smelt.notify.error("UI viewer " .. target .. ": " .. tostring(tree))
      return
    end
    -- Transfer only new registrations. Rejection must leave old owners live.
    table.move(child, 1, #child, #self + 1, self)
    child.mounted = true
    self.nested = self.nested or {}
    self.nested[opts.publish] = { slots = child.current, nested = child.nested, leaves = leaves }
    return tree
  end)
end

local function retire(old, keep)
  for target, entries in pairs(old.slots) do
    for key, slot in pairs(entries) do
      local new = keep and keep.slots[target] and keep.slots[target][key]
      if slot.owner and (not new or new.owner ~= slot.owner) then slot.owner:remove() end
    end
  end
  if not old.nested then return end
  for update, child in pairs(old.nested) do
    local next_child = keep and keep.nested and keep.nested[update]
    retire(child, next_child)
    if not next_child then update({}) end
  end
end

local function publish(nested, clear)
  if not nested then return end
  for update, child in pairs(nested) do
    publish(child.nested, clear)
    update(clear and {} or child.leaves)
  end
end

function Views:commit()
  self.mounted = true
  publish(self.nested)
end

function Views:cleanup(on_close)
  if #self == 0 and not self.nested then return on_close end
  return function()
    self:release()
    publish(self.nested, true)
    if on_close then on_close() end
  end
end

local mounts = {}
function internal.prepare_layout(node, previous, on_close)
  local prior = mounts[previous]
  local views <close> = internal.views(prior)
  views.current = {}
  local root = assert(views:expand(node), "layout has no content")
  views.mounted = true
  return root, function(id)
    if not id then views:release(); return end
    local old = mounts[id]
    local mount = { slots = views.current, nested = views.nested, close = on_close or (prior and prior.close) }
    mounts[id] = (next(mount.slots) or mount.nested or mount.close) and mount or nil
    if old then retire(old, mount) end
    publish(mount.nested)
    if not mounts[id] or id == "screen" then return end
    return function()
      if mounts[id] ~= mount then return end
      mounts[id] = nil
      retire(mount)
      if mount.close then mount.close() end
    end
  end
end

function internal.mount_screen(node)
  local root, finish = internal.prepare_layout(node, "screen")
  return root, function(accepted) finish(accepted and "screen") end
end

return Views
