-- Inspect a transcript image or prompt attachment full screen.
local surface = require("smelt.surface")
local glyphs = require("smelt.chrome.glyphs")

local M = {}
local IMAGE = smelt.ui.declare("image", { host = "overlay" })
local viewer

smelt.keymap.scope("image_viewer", {
  description = "Image viewer",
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

--- Show the image that `read` returns full screen, named `label`. `read` runs in
--- a task, and may return `nil, err` instead.
---@param label string
---@param read fun(): smelt.image.Image?, string?
function M.open(label, read)
  if viewer then return end
  local zoom, x, y = 100, 50, 50
  local win = smelt.win.new(smelt.buf.new(), { surface = "readonly_text", hide_cursor = true })
  local image, fit, width, height
  local status = "loading image"
  local paint = smelt.paint.new(function(slice)
    width, height = slice:width(), slice:height()
    fit = image and slice:image(image, zoom, x, y)
    if not fit then slice:put_str(0, 0, status) end
  end)
  local view = surface.new(IMAGE, false, {
    title = "image",
    context = function() return ("%s %s %d%%"):format(label, glyphs.sep, zoom) end,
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
  local loading = smelt.spawn(function()
    local err
    image, err = read()
    status = err and "image unavailable: " .. err or "image unavailable"
    paint:invalidate()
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
    loading:remove()
    paint:remove()
    viewer = nil
  end)
  viewer = view:overlay({
    blocks_agent = false, draggable = false,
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
end

-- These return false without an image, which passes the key on.
local function view_transcript_image()
  local image = smelt.transcript.image_at_cursor()
  if not image then return false end
  M.open(image.label, image.read)
end

local function view_prompt_image()
  local image = smelt.prompt.attachment_at_cursor()
  if not image then return false end
  M.open(image:label(), function() return image end)
end

smelt.keymap.set("", "<CR>", view_transcript_image, { scope = "transcript", description = "view the image under the cursor" })
smelt.keymap.on_action("transcript", "view_image", view_transcript_image)
smelt.keymap.on_action("prompt", "view_image", view_prompt_image)

return M
