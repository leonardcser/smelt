-- `/theme` - preview bundled UI + syntax themes.

local appearance_picker = require("smelt.widgets.appearance_picker")

local names, items = {}, {}
for i, scheme in ipairs(smelt.theme.list()) do
  names[i] = scheme.name
  local detail = scheme.detail or scheme.syntax or scheme.module
  items[i] = {
    label = scheme.name,
    description = (scheme.light and "light" or "dark") .. "  " .. (detail or ""),
  }
end

-- Show colorscheme `name` for the session, keeping the session tint.
local function use(name)
  local session = smelt.theme.session()
  session.theme = name
  local ok, err = pcall(smelt.theme.set_session, session)
  if not ok then smelt.notify.error(tostring(err)) end
  return ok
end

appearance_picker("theme", {
  desc = "preview UI and syntax themes",
  args = names,
  items = items,
  apply = function(arg)
    if use(arg) then
      smelt.notify.info("theme preview is session-local; add smelt.theme.apply(\"" .. arg .. "\") to init.lua to keep it")
    end
  end,
  on_select = function(item)
    if item and item.label and item.label ~= smelt.theme.session().theme then use(item.label) end
  end,
  on_enter = function(item)
    if item and item.label and use(item.label) then
      smelt.notify.info("theme preview selected for this session: " .. item.label)
    end
  end,
})
