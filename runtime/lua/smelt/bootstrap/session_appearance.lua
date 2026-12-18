local theme = smelt.theme
local state = smelt.state.get("smelt.appearance")
local install_layer = theme.set_layer

-- A plugin replacing the entire layer also takes over its reload policy.
function theme.set_layer(spec, patches)
  install_layer(spec, patches)
  state.theme, state.tint = nil, nil
end

---@class smelt.theme.Session
---@field theme? string Colorscheme slug or display name, overriding the config's whole theme.
---@field tint? integer|string|false|number[] Session accent. False or nil leaves colors unchanged.

--- Map the session accent to partial highlight styles. Replace this function to
--- choose which groups `/color` affects.
---@tier ui_host
---@type fun(color: integer|string|number[]): table<string, smelt.Style>
function smelt.theme.tint_groups(color)
  return { SmeltSlug = { bg = color }, SmeltSeparator = { fg = color } }
end

--- Return a copy of the appearance choices made by `/theme` and `/color`.
---@tier ui_host
---@type fun(): smelt.theme.Session
function smelt.theme.session()
  local tint = state.tint
  if type(tint) == "table" then tint = { table.unpack(tint) } end
  return { theme = state.theme, tint = tint }
end

--- Replace session appearance. Omitted fields clear previous choices.
--- Overrides survive reload and take precedence over config and ready hooks.
--- A successful reload reapplies the active tint using the new `tint_groups`.
--- Invalid colors or themes leave the previous choices intact.
---@tier ui_host
---@type fun(overrides: smelt.theme.Session)
function smelt.theme.set_session(overrides)
  if type(overrides) ~= "table" then error("theme.set_session: expected a table", 2) end
  for key in pairs(overrides) do
    if key ~= "theme" and key ~= "tint" then error("theme.set_session: unknown option " .. tostring(key), 2) end
  end
  local name, tint = overrides.theme, overrides.tint
  local spec
  if name ~= nil then spec = theme.spec(name) end
  if tint then tint = smelt.style.resolve({ fg = tint }).fg end
  -- Commit the choices only after the whole layer validates and installs.
  install_layer(spec, tint and theme.tint_groups(tint) or {})
  state.theme, state.tint = name, tint or nil
end

-- Config chooses the tint mapping. Rebuild it only in a committed generation.
smelt.events.on("ready", function()
  if state.tint then theme.set_session(theme.session()) end
end)
