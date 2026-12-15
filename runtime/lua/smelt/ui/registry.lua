-- The array contains the visible entries in display order. Each name owns a
-- stack so a registration can be undone even after another plugin replaces it.
local Registry = { slots = {} }

Registry.__index = Registry

function Registry.before(a, b)
  local left, right = a.order or math.huge, b.order or math.huge
  if left == right then return a.sequence < b.sequence end
  return left < right
end

local function show(self, entry, old)
  if self.change then self.change(entry, old) end
  if old then
    for i, item in ipairs(self) do
      if item == old then table.remove(self, i); break end
    end
  end
  if entry then
    self[#self + 1] = entry
    table.sort(self, Registry.before)
  end
end

function Registry:add(entry)
  local name = entry.name
  assert(type(name) == "string" and name ~= "", "expected a non-empty source name")
  local order = entry.order
  assert(order == nil or (type(order) == "number" and order == order), "expected a numeric order")
  local stack = self.stacks[name] or {}
  self.sequence = self.sequence + 1
  entry.sequence = stack[1] and stack[1].sequence or self.sequence
  show(self, entry, stack[#stack])
  self.stacks[name] = stack
  stack[#stack + 1] = entry
  if self.invalidate then self.invalidate() end
  return smelt.reg.new(function()
    if self.stacks[name] ~= stack then return end
    for i, item in ipairs(stack) do
      if item == entry then
        if i == #stack then show(self, stack[i - 1], entry) end
        table.remove(stack, i)
        if #stack == 0 then self.stacks[name] = nil end
        if self.invalidate then self.invalidate() end
        return
      end
    end
  end)
end

function Registry:remove(name)
  local stack = self.stacks[name]
  if not stack then return end
  show(self, nil, stack[#stack])
  self.stacks[name] = nil
  if self.invalidate then self.invalidate() end
end

function Registry.new(invalidate, change)
  return setmetatable({ stacks = {}, sequence = 0, invalidate = invalidate, change = change }, Registry)
end

return Registry
