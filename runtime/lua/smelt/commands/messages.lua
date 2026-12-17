-- Built-in /messages command. Log of Lua errors, warnings, and notices, with
-- the full body of the selected one.

local glyphs = require("smelt.chrome.glyphs")
local spans = require("smelt.widgets.spans")
local kit = require("smelt.widgets.rows")

local browse = kit.browser("messages")
local ENTRY = smelt.ui.declare("messages.entry")
local MUTED = kit.MUTED

smelt.keymap.scope("messages", {
  desc = "/messages dialog",
  extends = "dialog.view",
  actions = { clear = "Clear recorded messages and close" },
  keys = { { "n", "c", "clear" } },
})

local function glyph(kind)
  if kind == "error" then return glyphs.err, { fg = "ErrorMsg" } end
  if kind == "warn" then return glyphs.warn, { fg = "WarningMsg" } end
  if kind == "success" then return glyphs.ok, { fg = "SmeltSuccess" } end
  return glyphs.info, { fg = "SmeltHeading" }
end

local function first_line(text)
  return (tostring(text or ""):match("^[^\n]*"))
end

local function render(entry, width)
  local g, gs = glyph(entry.kind)
  return spans.cells(width, {
    { text = g, style = gs },
    { text = entry.source or "", w = width >= 60 and 16 or 10, style = MUTED },
    { text = first_line(entry.summary or entry.full), flex = true },
    { text = (entry.count or 1) > 1 and (entry.count .. "x") or "", w = 3, align = "right", style = MUTED },
    { text = kit.ago(entry.ts_ms), w = 4, align = "right", style = MUTED, min = 50 },
  })
end

local function body_lines(entry, width)
  local lines = {}
  local text = tostring(entry.full or entry.summary or "")
  local first = true
  for line in (text .. "\n"):gmatch("([^\n]*)\n") do
    for _, row in ipairs(smelt.text.wrap_prefixed(line, width, { prefix = "", cont_prefix = "  " })) do
      lines[#lines + 1] = { { text = row, style = not first and MUTED or nil } }
    end
    first = false
  end
  while #lines > 0 and lines[#lines][1].text == "" do lines[#lines] = nil end
  return lines
end

local function summary(entries)
  local errors, warnings = 0, 0
  for _, e in ipairs(entries) do
    if e.kind == "error" then errors = errors + 1 elseif e.kind == "warn" then warnings = warnings + 1 end
  end
  local parts = {}
  if errors > 0 then parts[#parts + 1] = errors .. (errors == 1 and " error" or " errors") end
  if warnings > 0 then parts[#parts + 1] = warnings .. (warnings == 1 and " warning" or " warnings") end
  if #parts == 0 and #entries > 0 then parts[1] = tostring(#entries) end
  return table.concat(parts, " " .. glyphs.sep .. " ")
end

local function show_entry(entry)
  local win = kit.body(function(width) return body_lines(entry, width) end)
  smelt.dialog.new({
    name = ENTRY,
    kind = "view", placement = "page",
    title = "messages " .. glyphs.crumb .. " " .. (entry.source or entry.kind),
    context = function()
      local level = entry.kind == "warn" and "warning" or entry.kind
      return entry.ts_ms and (level .. " " .. glyphs.sep .. " " .. kit.when(entry.ts_ms)) or level
    end,
    hints = { { "esc", "back" }, { "f1", "keys" } },
    panels = { { win, height = "fill" } },
    focus = win,
    scope = "dialog.view",
  }):wait()
end

local function open_messages()
  local cursor
  while true do
    local entries = smelt.messages.list()
    -- Newest first: the one that just went wrong is on top.
    local rows = {}
    for i = #entries, 1, -1 do rows[#rows + 1] = entries[i] end
    local picked
    picked, cursor = browse({
      title = "messages", context = summary(entries), scope = "messages",
      items = rows, cursor = cursor, render = render, preview = body_lines,
      empty = { "no messages" },
      hints = { { "enter", "open" }, { action = "clear" }, { "f1", "keys" } },
      actions = { clear = function(dialog) smelt.messages.clear(); dialog:close() end },
    })
    if not picked then break end
    show_entry(picked)
  end
end

smelt.cmd.register("messages", function() smelt.spawn(open_messages) end,
  { desc = "show recorded messages (errors, warnings)" })
