-- Files, search and resume share a list, a filter and an optional preview.
-- The controller supplies live windows; geometry changes only swap the layout.
local ui = smelt.ui
local PREVIEW_WIDTH = 85

return function(name)
  local compose = ui.composer(name, {
    root = { "header", "input", "count", "list", "preview", "extra", "footer" },
  }, "overlay")
  local declare = ui.declare
  local header, extra, footer = declare(name .. ".header"), declare(name .. ".preview"), declare(name .. ".footer")

  return function(opts)
    local selection = { on_select = opts.on_select }
    local p = {
      list = ui.leaf(opts.list), input = ui.leaf(opts.input), count = opts.count,
      preview = ui.leaf(opts.preview), extra = ui.slot(extra, selection),
      header = ui.slot(header, selection), footer = ui.slot(footer, selection),
    }
    local split = ui.split("horizontal", {
      key = opts.key, size = opts.size or "40%", min_first = 30, min_second = 30,
    })
    local filter = p.input
    if p.count then
      filter = ui.hbox({ { filter, width = "fill" }, { p.count, width = "fit" } })
    end
    local framed = not opts.surface.standalone
    local edge = framed and "Comment" or nil
    local detail = ui.vbox({ { p.preview, height = "fill" }, { p.extra, height = "fit" } })
    detail = ui.frame(detail, framed and {
      border = { top = edge, bottom = edge, right = edge },
      title = ui.title(opts.preview_title or " preview "),
    } or {})

    local last_width
    local function layout(width)
      last_width = width
      local wide = width >= PREVIEW_WIDTH
      -- The divider supplies the right edge when both panes are visible.
      local right = not wide and edge or nil
      local list = ui.frame(p.list, {
        border = { top = edge, left = edge, right = right }, title = ui.title(opts.title),
      })
      local input = ui.frame(filter, { border = { top = "Comment", left = edge, right = right, bottom = edge } })
      local body = ui.vbox({ { list, height = "fill" }, { input, height = framed and 3 or 2 } })
      if wide then body = split:layout(body, detail) end
      return compose("root", {
        default = ui.vbox({
          { p.header, height = "fit" }, { body, height = "fill" }, { p.footer, height = "fit" },
        }),
        parts = p, required = { "input", "list" },
        data = { width = width, on_select = opts.on_select },
      })
    end

    local overlay = opts.surface:overlay({
      name = opts.name, layout = layout(opts.surface:width()), scope = opts.key, actions = opts.actions,
    })
    opts.list:on("resized", function()
      local rect = overlay:rect()
      if rect and rect.width ~= last_width and overlay:set_layout(layout(rect.width)) then
        opts.on_resize()
      end
    end)
    opts.input:focus()
    return overlay
  end
end
