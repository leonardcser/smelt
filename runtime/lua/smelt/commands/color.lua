-- `/color` - set the current session's task-slug color. A session keeps its
-- color: resuming it shows the color again.

local colors, items = {}, { { label = "default", description = "clear session color", prefix = "○ " } }
for _, p in ipairs(smelt.theme.presets) do
  colors[p.name] = p.ansi
  items[#items + 1] = { label = p.name, description = p.detail, prefix_style = { fg = p.ansi }, prefix = "● " }
end

-- Color names by session ID.
local chosen = smelt.state.persistent("session_color")
local before_picker

-- Tint the session with color `name`; "default" clears the tint.
local function tint(name)
  if name ~= "default" and not colors[name] then
    smelt.notify.error("unknown color: " .. name)
    return
  end
  local session = smelt.theme.session()
  session.tint = colors[name]
  smelt.theme.set_session(session)
  return true
end

local function choose(name)
  if tint(name) then chosen[smelt.session.id()] = name ~= "default" and name or nil end
end

local function show(id)
  if colors[chosen[id]] then tint(chosen[id]) end
end

smelt.events.on("ready", function() show(smelt.session.id()) end)
smelt.events.on("session_started", show)
smelt.events.on("session_ended", function(id)
  if chosen[id] then tint("default") end
end)

smelt.cmd.register_picker("color", {
  desc       = "set or clear session color",
  items      = items,
  apply      = choose,
  prepare    = function() before_picker = smelt.theme.session() end,
  on_select  = function(item) tint(item.label) end,
  on_enter   = function(item) choose(item.label) end,
  on_dismiss = function() smelt.theme.set_session(before_picker) end,
})
