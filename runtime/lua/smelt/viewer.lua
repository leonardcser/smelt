-- Register a command that opens a read-only view on demand. `spec.build(width)`
-- returns the rows for the body's width; `spec.title` and `spec.context`
-- head it. Plugins can add rows below through the `<name>.footer` slot.
local rows = require("smelt.widgets.rows")

return function(name, desc, spec)
  local declare = smelt.ui.declare
  local footer = declare(name .. ".footer")
  declare(name, { host = "viewer", panels = { "body" } })
  smelt.cmd.register(name, function()
    smelt.ui.show({
      name = name,
      kind = "view",
      title = spec.title,
      context = spec.context,
      hints = spec.hints or { { "q", "close" }, { "f1", "keys" } },
      scope = "dialog.view",
      panels = {
        { function() return (rows.body(spec.build)) end, name = "body", height = "fill" },
        { smelt.ui.slot(footer), height = "fit" },
      },
    })
  end, { description = desc })
end
