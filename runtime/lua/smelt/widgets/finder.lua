-- Files, search and resume share a list, a filter and a preview. The
-- controller supplies live windows; geometry changes only swap the layout:
-- the preview beside the results when wide, above them when narrow and
-- tall, hidden when the terminal is small both ways. The surface draws the
-- chrome, so the controller's title and keys reach the header; an optional
-- `count` node sits right of the query.
local ui = smelt.ui
local kit = require("smelt.widgets.panes")

-- Below this width the panes stack; below this height as well, only the
-- results show.
local SIDE_BY_SIDE, STACKED = 60, 24

local function arrangement(width, height)
  if width >= SIDE_BY_SIDE then return "side" end
  if height >= STACKED then return "stack" end
  return "results"
end

return function(name)
  local compose = ui.composer(name, {
    root = { "header", "input", "count", "list", "preview", "extra", "footer" },
  }, "overlay")
  local declare = ui.declare
  local header, extra, footer = declare(name .. ".header"), declare(name .. ".preview"), declare(name .. ".footer")

  -- `opts`: the `list`, `input` and `preview` windows (the preview keeps its
  -- own padding, as a line-number gutter insets text), an optional `count`
  -- node, `on_select`, `key` (keymap scope and split key), `size` (results
  -- width beside the preview), `name`, `surface`, `actions` and `on_resize`.
  return function(opts)
    local selection = { on_select = opts.on_select }
    local filter, filter_rows = kit.filter(opts.input, opts.count)
    kit.body(opts.list)
    local p = {
      list = ui.leaf(opts.list), input = filter, count = opts.count,
      preview = ui.leaf(opts.preview), extra = ui.slot(extra, selection),
      header = ui.slot(header, selection), footer = ui.slot(footer, selection),
    }
    local split = kit.split(opts.key, { size = opts.size or "40%", min_first = 28, min_second = 30 })

    local shown
    local function layout(width, height)
      shown = arrangement(width, height)
      local results = ui.vbox({ { p.list, height = "fill" }, { p.input, height = filter_rows } })
      local detail = ui.vbox({
        { p.preview, height = "fill" }, { p.extra, height = "fit" },
      })
      local body = results
      if shown == "side" then
        body = split:layout(results, detail)
      elseif shown == "stack" then
        body = ui.vbox({ { detail, height = "45%" }, { kit.rule(), height = 1 }, { results, height = "fill" } })
      end
      return compose("root", {
        default = ui.vbox({
          { p.header, height = "fit" }, { body, height = "fill" }, { p.footer, height = "fit" },
        }),
        parts = p, required = { "input", "list" },
        data = { width = width, height = height, arrangement = shown, on_select = opts.on_select },
      })
    end

    local surface = opts.surface
    local overlay = surface:overlay({
      name = opts.name, layout = layout(surface:width(), surface:height()), scope = opts.key, actions = opts.actions,
    })
    opts.list:on("resized", function()
      local rect = overlay:rect()
      if rect and arrangement(rect.width, rect.height) ~= shown
        and surface:set_layout(layout(rect.width, rect.height)) then
        opts.on_resize()
      end
    end)
    opts.input:focus()
    return overlay
  end
end
