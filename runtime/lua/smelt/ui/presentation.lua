-- Presentation rules are data, not layout factories. Resolve per property so a
-- narrower override doesn't undo another plugin's unrelated preferences.
local internal = __smelt_internal.ui
local Registry = require("smelt.ui.registry")
local catalog = Registry.slots
local presentation = Registry.new()

function internal.check_placement(name, value)
  if value == "docked" or value == "center" or value == "page" then return end
  assert(name ~= value and catalog[value] and catalog[value].destination,
    "expected docked, center, page or a viewer destination: " .. tostring(value))
end

-- Window properties compose independently. Values such as a style or prefix
-- are atomic: a rule may replace a style table with a theme group name.
local function merge(opts, key, value)
  if key == "window" then
    opts.window = opts.window or {}
    for k, v in pairs(value) do opts.window[k] = v end
  else
    opts[key] = value
  end
end

---@class smelt.ui.PresentationOpts
---@field placement? string `docked`, `center`, `page` or a destination such as `screen.right`.
---@field width? integer|string Columns, or a percentage such as `"70%"`.
---@field height? integer|string Rows, or a percentage such as `"40%"`.
---@field window? smelt.win.Opts Picker window options.

--- Configure the next open of a named host. See `ui.slots()` for supported
--- options. `"*"` defaults apply only to hosts supporting each option.
--- Picker `window` options merge by property, not by style attribute.
--- Removing the registration restores earlier preferences.
---@type fun(name: string, opts: smelt.ui.PresentationOpts): smelt.Reg
function smelt.ui.configure(name, opts)
  assert(type(name) == "string" and name ~= "", "expected a non-empty host name")
  opts = __smelt_internal.options("smelt.ui.PresentationOpts", opts)
  local values = {}
  local supported = catalog[name] and catalog[name].options
  for key, value in pairs(opts) do
    assert(not supported or supported[key], name .. " does not support " .. tostring(key))
    if key == "width" or key == "height" then
      internal.check_height(value)
    elseif key == "placement" then
      internal.check_placement(name, value)
    end
    merge(values, key, value)
  end
  return presentation:add({ name = name, opts = values })
end

--- Resolve presentation for a host. Returns a new table with `defaults`,
--- wildcard preferences, then the named view's preferences in that order.
---@type fun(name?: string, defaults?: table): table
function smelt.ui.presentation(name, defaults)
  local opts = {}
  for k, v in pairs(defaults or {}) do merge(opts, k, v) end
  local supported = catalog[name] and catalog[name].options
  local function apply(key)
    for _, rule in ipairs(presentation.stacks[key] or {}) do
      for k, v in pairs(rule.opts) do
        if not supported or supported[k] then merge(opts, k, v) end
      end
    end
  end
  apply("*")
  if name then apply(name) end
  return opts
end
