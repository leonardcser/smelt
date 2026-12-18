-- Use the same cell box when preparing and displaying an attachment.
local cols, rows = 48, 12
local images, overlay = {}, nil

local function refresh()
  local current = {}
  for _, image in ipairs(smelt.prompt.attachments()) do
    local key = image:key()
    if not images[key] and not current[key] then image:prewarm(cols, rows, "bottom") end
    current[key] = image
  end
  images = current
end

local function close()
  if overlay then overlay:close(); overlay = nil end
end

local function display(pos)
  close()
  if not pos then return end
  if not images[pos.key] then refresh() end
  local image = images[pos.key]
  local picture = image and image:fit(cols, rows, "bottom")
  if not picture then return end
  local width, height = picture:size()
  if width > pos.width or height > pos.row then return end
  local win = smelt.win.new(picture:buffer(), { surface = "inert", scrollbar = false })
  overlay = smelt.overlay.new({
    name = "smelt.attachment_preview", modal = false, border = false, z = 65535,
    anchor = "screen_at", row = pos.row - height, col = pos.col,
    width = width, height = height, layout = smelt.ui.leaf(win),
  })
end

--- Remove the bundled preview with `smelt.prompt.attachment_preview:remove()`.
--- Observe `prompt_attachment` to display pictures in your own layout.
---@tier ui_host
---@type smelt.Reg
smelt.prompt.attachment_preview = smelt.reg.compose(
  smelt.prompt.win:on("text_changed", refresh),
  smelt.signal.on("prompt_attachment", display),
  smelt.events.on("ready", function()
    refresh()
    display(smelt.signal.get("prompt_attachment"))
  end),
  smelt.reg.new(function() close(); images = {} end)
)
