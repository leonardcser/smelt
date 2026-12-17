-- Enter on a show_image block: inspect its saved snapshot full screen.
local surface = require("smelt.surface")
local glyphs = require("smelt.chrome.glyphs")

local M = {}
local IMAGE = smelt.ui.declare("image", { host = "overlay" })
local viewer

smelt.keymap.scope("image_viewer", {
  desc = "Image viewer",
  actions = {
    zoom_in = "Zoom in", zoom_out = "Zoom out", fit = "Fit to screen",
    left = "Pan left", right = "Pan right", up = "Pan up", down = "Pan down",
    close = "Close image",
  },
  keys = {
    { "", "+", "zoom_in" }, { "", "=", "zoom_in" }, { "", "-", "zoom_out" },
    { "", "f", "fit" }, { "", "<Left>", "left" }, { "", "<Right>", "right" },
    { "", "<Up>", "up" }, { "", "<Down>", "down" },
    { "", "q", "close" }, { "", "<Esc>", "close" }, { "", "<C-c>", "close" },
  },
})

function M.open(row)
  if viewer then return true end
  local data = smelt.transcript.display_field_at_row("image", row)
  if not data then return false end
  local zoom, x, y = 100, 50, 50
  local win = smelt.win.new(smelt.buf.new(), { surface = "readonly_text", hide_cursor = true })
  local fit, width, height
  local paint = smelt.paint.new(function(slice)
    width, height = slice:width(), slice:height()
    fit = slice:image(data, zoom, x, y)
    if not fit then slice:put_str(0, 0, "image unavailable") end
  end)
  local output = smelt.transcript.output_at_row(row) or {}
  local name = (output.title or ""):match("[^/%s]+$") or "image"
  local view = surface.new(IMAGE, false, {
    title = "image",
    context = function() return ("%s %s %d%%"):format(name, glyphs.sep, zoom) end,
    hints = { { "+ -", "zoom" }, { action = "fit" }, { "drag", "pan" }, { "f1", "keys" } },
  })
  -- Position is a percentage of overflow. Preserve the image point beneath
  -- the anchor as the overflow changes, clamping at the edges.
  local function axis(pos, size, view, z, anchor, delta)
    local range = size * z / 100 - view
    if range <= 0 then return 50 end
    local offset = (pos / 100 - 0.5) * math.max(0, size * zoom / 100 - view)
    local cursor = anchor and anchor + 0.5 - view / 2 or 0
    offset = (offset + cursor) * z / zoom - cursor + delta
    return math.max(0, math.min(100, 50 + 100 * offset / range))
  end
  local function update(z, ev, dx, dy)
    if not fit then return end
    z = math.max(100, math.min(1600, math.floor(z + 0.5)))
    local px = axis(x, fit.width, width, z, ev and ev.x, dx or 0)
    local py = axis(y, fit.height, height, z, ev and ev.y, dy or 0)
    if zoom == z and x == px and y == py then return end
    zoom, x, y = z, px, py
    paint:invalidate()
    view:invalidate()
  end
  local function pan(dx, dy) update(zoom, nil, dx, dy) end
  paint:on("wheel", function(ev)
    if ev.ctrl and ev.dy ~= 0 then
      update(zoom * 1.25 ^ -ev.dy, ev)
    else
      pan(6 * ev.dx, 3 * ev.dy)
    end
  end)
  local drag
  paint:on("press", function(ev)
    if ev.button ~= "left" then return end
    if ev.clicks == 2 then update(zoom == 100 and 200 or 100, ev) end
    drag = ev
  end)
  paint:on("drag", function(ev)
    if not drag then return end
    pan(drag.x - ev.x, drag.y - ev.y)
    drag = ev
  end)
  paint:on("release", function() drag = nil end)
  win:on("close", function()
    paint:remove()
    viewer = nil
  end)
  viewer = view:overlay({
    blocks_agent = false, draggable = false, resizable = false,
    layout = smelt.ui.vbox({
      { smelt.ui.leaf(win), height = 0 },
      { smelt.ui.leaf(paint), height = "fill" },
    }),
    scope = "image_viewer",
    actions = {
      zoom_in = function() update(zoom * 1.25) end,
      zoom_out = function() update(zoom / 1.25) end,
      fit = function() update(100) end,
      left = function() pan(-6, 0) end,
      right = function() pan(6, 0) end,
      up = function() pan(0, -3) end,
      down = function() pan(0, 3) end,
      close = function() win:close() end,
    },
  })
  win:focus()
  return true
end

smelt.keymap.set("", "<CR>", function()
  return M.open()
end, { scope = "transcript", desc = "inspect transcript image" })

return M
