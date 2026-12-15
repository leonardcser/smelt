-- Register a command that produces styled, read-only output on demand.
return function(name, desc, render)
  local declare = smelt.ui.declare
  local footer = declare(name .. ".footer")
  declare(name, { host = "viewer", panels = { "body" } })
  smelt.cmd.register(name, function()
    smelt.ui.show({
      name = name, title = name, placement = "center", scope = "dialog.view",
      panels = {
        { function()
          local buf = smelt.buf.new({ readonly = true })
          render(buf)
          return smelt.ui.text({ buf = buf, interactive = true, pad_left = 0, pad_right = 0 })
        end, name = "body", height = "fill" },
        { smelt.ui.slot(footer), height = "fit" },
      },
    })
  end, { desc = desc })
end
