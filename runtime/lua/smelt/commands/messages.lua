-- Built-in /messages command. Log of Lua errors, warnings, and notices, with
-- the full body of the selected one.

local glyphs = require("smelt.chrome.glyphs")
local row_kit = require("smelt.widgets.rows")

local browse = row_kit.browser("messages")
local ENTRY = smelt.ui.declare("messages.entry")
local MUTED = row_kit.MUTED

smelt.keymap.scope("messages", {
  description = "/messages dialog",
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
  local count = (entry.count or 1) > 1 and (entry.count .. "x") or ""
  return { cells = {
    { name = "icon", text = g, style = gs },
    { name = "source", text = entry.source or "", w = width >= 60 and 16 or 10, style = { fg = "Comment" } },
    { name = "summary", text = first_line(entry.summary or entry.full), flex = true },
    { name = "count", text = count, w = 3, align = "right", style = { fg = "Comment" } },
    { name = "age", text = row_kit.ago(entry.ts_ms), w = 4, align = "right", style = { fg = "Comment" }, min = 50 },
  } }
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

local function detail(entry)
  local win = row_kit.body(function(width) return body_lines(entry, width) end)
  return {
    name = ENTRY,
    kind = "view",
    title = "messages " .. glyphs.crumb .. " " .. (entry.source or entry.kind),
    context = function()
      local level = entry.kind == "warn" and "warning" or entry.kind
      return entry.ts_ms and (level .. " " .. glyphs.sep .. " " .. row_kit.when(entry.ts_ms)) or level
    end,
    hints = { { "esc", "back" }, { "f1", "keys" } },
    panels = { { win, height = "fill" } },
    focus = win,
    scope = "dialog.view",
  }
end

local function open_messages()
  local entries = smelt.messages.list()
  -- Newest first: the one that just went wrong is on top.
  local rows = {}
  for i = #entries, 1, -1 do rows[#rows + 1] = entries[i] end
  browse({
    title = "messages", context = summary(entries), scope = "messages",
    items = rows, render = render, preview = body_lines, detail = detail,
    empty = { "no messages" },
    hints = { { "enter", "open" }, { action = "clear" }, { "f1", "keys" } },
    actions = { clear = function(dialog) smelt.messages.clear(); dialog:close() end },
  })
end

smelt.cmd.register("messages", function() smelt.spawn(open_messages) end,
  { description = "show recorded messages (errors, warnings)" })
