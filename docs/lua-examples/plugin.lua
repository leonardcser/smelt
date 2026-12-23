-- A small hot-reload-friendly plugin.
-- Copy to ~/.config/smelt/plugins/example_plugin.lua; smelt autoloads plugin
-- files in filename order after ~/.config/smelt/init.lua.

local state = smelt.state.get("example_plugin")
state.pings = state.pings or 0

local function ping(ctx)
  state.pings = (state.pings or 0) + 1
  local target = ctx.args[1] or "smelt"
  smelt.notify.info(string.format("ping %s (%d)", target, state.pings))
end

smelt.cmd.register("example-ping", ping, {
  description = "increment the example plugin counter",
  args = { "name?" },
})

-- Declare in the module body. Each reload runs this file again in a fresh
-- generation, which adds the source again.
smelt.statusline:add("example_plugin", function()
  if (state.pings or 0) == 0 then return {} end
  return { {
    text = " pings " .. state.pings,
    style = { fg = "SmeltAccent" },
    priority = 4,
    separated = true,
  } }
end)

-- Effects such as notifications run in event handlers, not the module body.
smelt.events.on("ready", function(ctx)
  if ctx.kind == "reload" then
    smelt.notify.info("example plugin reloaded")
  end
end)
