-- Commands can declare their targets on load, even without a renderer.
smelt.ui = smelt.ui or {}
local catalog = require("smelt.ui.registry").slots

local hosts = {
  viewer = { placement = true, width = true, height = true },
  overlay = { width = true, height = true },
  picker = { window = true },
}

--- A standard host with built-in presentation options.
---@alias smelt.ui.Host "viewer"|"overlay"|"picker"

local known = {}
for _, options in pairs(hosts) do
  for key in pairs(options) do known[key] = true end
end

local function capabilities(host)
  if type(host) == "string" then return assert(hosts[host], "unknown UI host: " .. host) end
  assert(host == nil or type(host) == "table", "expected a host name or list of presentation options")
  local options = {}
  for _, key in ipairs(host or {}) do
    assert(known[key], "unknown presentation option: " .. tostring(key))
    options[key] = true
  end
  return options
end

---@class smelt.ui.DeclareOpts
---@field panels? string[] Names of the default panels, in order.
---@field host? smelt.ui.Host|string[] Standard host, or the presentation options the target supports.
---@field destination? boolean Whether the slot can host independently opened viewers.

--- Advertise a lazy slot and its default panels. Returns the target name.
---@type fun(target: string, opts?: smelt.ui.DeclareOpts): string
function smelt.ui.declare(target, opts)
  assert(type(target) == "string" and target ~= "", "expected a slot name")
  assert(not (catalog[target] and catalog[target].stages), "already declared layout: " .. target)
  opts = __smelt_internal.options("smelt.ui.DeclareOpts", opts)
  local names, seen = {}, {}
  for i, name in ipairs(opts.panels or {}) do
    assert(type(name) == "string" and name ~= "", "expected a source name")
    assert(not seen[name], "duplicate panel name: " .. name)
    names[i], seen[name] = name, true
  end
  catalog[target] = { names = names, options = capabilities(opts.host), destination = opts.destination == true }
  return target
end
