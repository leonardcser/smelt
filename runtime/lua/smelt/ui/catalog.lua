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

--- Advertise a lazy slot and its default panels. Returns the target name.
--- Set `destination` only for slots that can host independently opened viewers.
---@type fun(target: string, opts?: { panels?: string[], host?: smelt.ui.Host|string[], destination?: boolean }): string
function smelt.ui.declare(target, opts)
  assert(type(target) == "string" and target ~= "", "expected a slot name")
  assert(not (catalog[target] and catalog[target].stages), "already declared layout: " .. target)
  opts = opts or {}
  assert(type(opts) == "table", "ui.declare: expected a table of options")
  for key in pairs(opts) do
    assert(key == "host" or key == "panels" or key == "destination", "unknown declaration option: " .. tostring(key))
  end
  local names, seen = {}, {}
  for i, name in ipairs(opts.panels or {}) do
    assert(type(name) == "string" and name ~= "", "expected a source name")
    assert(not seen[name], "duplicate panel name: " .. name)
    names[i], seen[name] = name, true
  end
  catalog[target] = { names = names, options = capabilities(opts.host), destination = opts.destination == true }
  return target
end
