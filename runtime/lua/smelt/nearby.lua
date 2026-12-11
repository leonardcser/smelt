-- Values kept around a selection, by key, so stepping to a neighbor shows
-- it at once. `keep` names the keys worth keeping: the others are dropped,
-- and the missing ones load in the background. A kept value can warm its
-- highlighting too, so it also shows coloured at once.

local slot = require("smelt.slot")

---@class smelt.Nearby.Target
---@field key any Names the value; values of equal keys are interchangeable.
---@field value? any The value, when the caller has it already.

---@class smelt.Nearby
---@field private entries table<any, { value: any, warm?: smelt.document.Warm }>
local Nearby = {}
Nearby.__index = Nearby

local M = {}

-- `opts.load(target)` returns the value of a target, or nil; it may yield.
-- `opts.warm(value, target)` may return a `smelt.document.Warm` that lasts
-- while the value is kept.
---@param opts { load: fun(target: smelt.Nearby.Target): any, warm?: fun(value: any, target: smelt.Nearby.Target): smelt.document.Warm? }
---@return smelt.Nearby
function M.new(opts)
  return setmetatable({ load = opts.load, warm = opts.warm, entries = {}, task = slot.new() }, Nearby)
end

-- The kept value of `key`, if any.
function Nearby:get(key)
  local kept = self.entries[key]
  return kept and kept.value
end

local function entry(self, target, value)
  return { value = value, warm = self.warm and self.warm(value, target) or nil }
end

local function release(kept)
  if kept.warm then kept.warm:release() end
end

-- Keep the values of `targets` and drop the others. A target that carries
-- its `value` keeps that one. Missing values load in the background in
-- order, and `loaded(target, value)` runs for each.
---@param targets smelt.Nearby.Target[]
---@param loaded? fun(target: smelt.Nearby.Target, value: any)
function Nearby:keep(targets, loaded)
  local entries, missing, queued = {}, {}, {}
  for _, target in ipairs(targets) do
    local key, kept = target.key, self.entries[target.key]
    -- The first target of a key names its value.
    if not (entries[key] or queued[key]) then
      if kept and (target.value == nil or kept.value == target.value) then
        entries[key] = kept
      elseif target.value ~= nil then
        entries[key] = entry(self, target, target.value)
      else
        queued[key] = true
        missing[#missing + 1] = target
      end
    end
  end
  for key, kept in pairs(self.entries) do
    if entries[key] ~= kept then release(kept) end
  end
  self.entries = entries
  if #missing == 0 then
    self.task:cancel()
    return
  end
  self.task:run(nil, function()
    for _, target in ipairs(missing) do
      local value = self.load(target)
      -- A newer `keep` replaced this one while the value loaded.
      if self.entries ~= entries then return end
      if value ~= nil then
        entries[target.key] = entry(self, target, value)
        if loaded then loaded(target, value) end
      end
    end
  end)
end

-- Stop loading; the kept values stay.
function Nearby:cancel()
  self.task:cancel()
end

-- Drop every value and stop loading.
function Nearby:clear()
  self:keep({})
end

return M
