-- Decisions and short views dock in place of the prompt. Browsers fill
-- the workspace, leaving the screen's bars and key hints visible.
--
-- Kinds: `sheet` (a decision at the prompt), `list` (browse and act),
-- `view` (read), `hud` (live and non-modal) and `picker` (filter and
-- choose above the prompt).

local M = {}

-- Below this width drawers and boxes take the full width.
local NARROW = 70

function M.term()
  local size = smelt.terminal.size()
  return size.width or 120, size.height or 36
end

function M.narrow()
  return M.term() < NARROW
end

-- The placement of a surface of `kind`: `{ mode = "docked", height? }`,
-- `{ mode = "slot", slot }`, or overlay options with `mode = "overlay"`.
-- `box` marks a framed box.
function M.get(kind, spec)
  local w = M.term()
  local narrow = w < NARROW
  spec = spec or {}

  local target = spec.placement
  local height = spec.height or (spec.max_height and "fit")
  local viewer = kind == "list" or kind == "view"
  if not target and viewer and height ~= "fit" then target = "page" end
  -- Follow the workspace as bars, slots and the terminal change size.
  local function page(default)
    return { mode = "overlay", placement = "page", anchor = "region", target = "workspace", attach = "s",
      width = spec.width or "100%", height = height or default,
      resizable = spec.resizable ~= false and { top = true } or false }
  end
  if target == "page" then return page("100%") end
  if target == "center" then
    local sheet = not kind or kind == "sheet"
    local width = sheet and (narrow and w or math.min(66, w - 8)) or "85%"
    return { mode = "overlay", placement = "center", anchor = "center", width = spec.width or width,
      height = height or (sheet and "fit" or "75%"), box = true }
  end
  if target and target ~= "docked" then return { mode = "slot", slot = target, height = height or "fill" } end
  if kind == "hud" then
    if narrow then return { mode = "slot", slot = "screen.top" } end
    return { mode = "overlay", anchor = "screen_at", corner = "ne", row = 1, col = 1,
      width = math.min(60, w - 2), height = "fit", modal = false, box = true,
      draggable = true, resizable = true }
  end
  local default = viewer and "100%" or "fit"
  -- Docked surfaces sit under floating ones, so one opened from a page or box
  -- floats in the same place.
  if __smelt_internal.overlay.modal_open() then return page(default) end
  return { mode = "docked", height = height or default }
end

return M
