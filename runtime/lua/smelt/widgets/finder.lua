-- Files, search and resume share a list, a filter and a preview. The
-- controller supplies live windows; geometry changes only swap the layout:
-- the preview beside the results when wide, above them when narrow and
-- tall, hidden when the terminal is small both ways. The surface draws the
-- chrome, so the controller's title and keys reach the header; an optional
-- `count` node sits right of the query.
local ui = smelt.ui
local panes = require("smelt.widgets.panes")

-- The panes sit side by side once both reach their minimum widths (plus the
-- rule between them); narrower, they stack; shorter than this as well, only
-- the results show.
local MIN_LIST, MIN_PREVIEW, STACKED = 28, 30, 24

local function arrangement(min_list, min_preview, width, height)
  if panes.fits(width, min_list, min_preview) then return "side" end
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
  -- node, `on_select`, `key` (keymap scope and split key), `size` and
  -- `min_size` (results width beside the preview, and its minimum),
  -- `min_preview`, `name`, `surface`, `actions` and `on_resize`.
  return function(opts)
    local selection = { on_select = opts.on_select }
    panes.body(opts.input)
    panes.body(opts.list)
    local p = {
      list = ui.leaf(opts.list), input = panes.filter(opts.input, opts.count), count = opts.count,
      preview = ui.leaf(opts.preview), extra = ui.slot(extra, selection),
      header = ui.slot(header, selection), footer = ui.slot(footer, selection),
    }
    local min_list, min_preview = opts.min_size or MIN_LIST, opts.min_preview or MIN_PREVIEW
    local split = panes.split(opts.key, { size = opts.size or "40%", min_first = min_list, min_second = min_preview })

    local shown
    local function layout(width, height)
      shown = arrangement(min_list, min_preview, width, height)
      local results = ui.vbox({ { p.list, height = "min:1" }, { p.input, height = "fit" } })
      local detail = ui.vbox({
        { p.preview, height = "fill" }, { p.extra, height = "fit" },
      })
      local body = results
      if shown == "side" then
        body = split:layout(results, detail)
      elseif shown == "stack" then
        body = ui.vbox({ { detail, height = "45%" }, { panes.rule(), height = 1 }, { results, height = "fill" } })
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
      if rect and arrangement(min_list, min_preview, rect.width, rect.height) ~= shown
        and surface:set_layout(layout(rect.width, rect.height)) then
        opts.on_resize()
      end
    end)
    opts.input:focus()
    return overlay
  end
end
