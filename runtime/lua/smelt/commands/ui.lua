-- Inspect declarations, not rendered text. Never run another source for discovery.
local ui = smelt.ui

require("smelt.viewer")("ui", "inspect UI sources and layout parts", function(buf)
  local lines = {}
  for _, row in ipairs(ui.windows()) do
    local source = row.target and (row.target .. "." .. (row.source or "?")) or row.owner
    local size = string.format(" %dx%d", row.rect.width, row.rect.height)
    lines[#lines + 1] = {
      { text = row.focused and "> " or "  ", style = "SmeltAccent" },
      { text = source .. size },
      { text = "  " .. table.concat(row.scopes, " / "), style = "Comment" },
    }
  end
  for _, slot in ipairs(ui.slots()) do
    local sources = ui.sources(slot.name)
    local opts = ui.presentation(slot.name)
    local rules = {}
    for _, key in ipairs(slot.options) do
      local value = opts[key]
      if key == "window" and value then value = "configured" end
      rules[#rules + 1] = value and key .. "=" .. tostring(value) or key
    end
    lines[#lines + 1] = {
      { text = " " .. slot.name, style = "SmeltAccent" },
      { text = slot.structural and "  layout" or slot.destination and "  destination" or "  slot", style = "Comment" },
      { text = "  " .. table.concat(rules, " ") },
    }
    for _, source in ipairs(sources) do
      local label = source.hidden and "hidden" or source.builtin and "default" or "added"
      if source.depth > 0 then label = label .. " · " .. source.depth .. " registered" end
      local parts = source.parts and "  " .. table.concat(source.parts, ", ") or ""
      lines[#lines + 1] = {
        { text = "   " .. source.name },
        { text = "  " .. label, style = "Comment" },
        { text = parts },
      }
    end
  end
  buf:set_lines(lines)
end)
