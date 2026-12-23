-- Inspect declarations, not rendered text. Never run another source for discovery.
local ui = smelt.ui
local glyphs = require("smelt.chrome.glyphs")
local spans = require("smelt.widgets.spans")
local rows = require("smelt.widgets.rows")

local MUTED = rows.MUTED

local function window_rows(width)
  local lines = { rows.section("windows", width) }
  for _, row in ipairs(ui.windows()) do
    local source = row.target and (row.target .. "." .. (row.source or "?")) or row.owner
    lines[#lines + 1] = spans.cells(width, {
      { text = row.focused and glyphs.ptr or " ", style = { fg = "SmeltAccent" } },
      { text = source, w = width >= 70 and 28 or nil, flex = width < 70 },
      { text = string.format("%dx%d", row.rect.width, row.rect.height), w = 7, align = "right", style = MUTED },
      { text = table.concat(row.scopes, " " .. glyphs.sep .. " "), flex = true, style = MUTED, min = 70 },
    })
  end
  return lines
end

local function slot_rows(width)
  local lines = { rows.section("slots", width) }
  for _, slot in ipairs(ui.slots()) do
    local opts = ui.presentation(slot.name)
    local rules = {}
    for _, key in ipairs(slot.options) do
      local value = opts[key]
      if key == "window" and value then value = "configured" end
      rules[#rules + 1] = value and key .. "=" .. tostring(value) or key
    end
    lines[#lines + 1] = spans.cells(width, {
      { text = " " },
      { text = slot.name, w = width >= 70 and 28 or nil, flex = width < 70 },
      { text = slot.structural and "layout" or slot.destination and "destination" or "slot", w = 11, style = MUTED },
      { text = table.concat(rules, " "), flex = true, style = MUTED, min = 70 },
    })
    for _, source in ipairs(ui.sources(slot.name)) do
      local label = source.hidden and "hidden" or source.builtin and "default" or "added"
      if source.depth > 0 then label = label .. " " .. glyphs.sep .. " " .. source.depth .. " registered" end
      lines[#lines + 1] = spans.cells(width, {
        { text = " " },
        { text = "  " .. source.name, w = width >= 70 and 28 or nil, flex = width < 70 },
        { text = label, w = 11, style = MUTED },
        { text = source.parts and table.concat(source.parts, ", ") or "", flex = true, min = 70 },
      })
    end
  end
  return lines
end

require("smelt.viewer")("ui", "inspect UI sources and layout parts", {
  title = "UI",
  context = function() return #ui.windows() .. " windows " .. glyphs.sep .. " " .. #ui.slots() .. " slots" end,
  build = function(width)
    local lines = window_rows(width)
    lines[#lines + 1] = rows.blank()
    return rows.add(lines, slot_rows(width))
  end,
})
