-- The inspector: one live HUD with a tab per registered section. Each
-- section's key opens the inspector on it, switches to it, or closes the
-- inspector when it is already showing. The open tab survives `/reload`.

local glyphs = require("smelt.chrome.glyphs")
local hud = require("smelt.widgets.hud")

local M = {}

local saved = smelt.state.get("inspector")
local Registry = require("smelt.ui.registry")
local tabs, active, host

local function tabs_context()
  local out = {}
  for i, entry in ipairs(tabs) do
    if i > 1 then out[#out + 1] = { text = " " .. glyphs.sep .. " ", style = { fg = "Comment" } } end
    out[#out + 1] = { text = entry.tab.label, style = entry == active and { fg = false, bold = true } or { fg = "Comment" } }
  end
  return out
end

local function call(entry, event)
  if not entry or not entry.tab[event] then return end
  local ok, err = pcall(entry.tab[event])
  if not ok then smelt.notify.error("inspector " .. entry.name .. "." .. event .. ": " .. tostring(err)) end
end

host = hud.host({
  name = "inspector", title = "inspector", context = tabs_context, interval = 500,
  lines = function(w, rows) return active.tab.lines(w, rows) end,
})

local function select_tab(entry)
  if entry == active then return end
  call(active, "on_hide")
  active = entry
  saved.tab = entry and entry.name
  if not entry then return host:close() end
  call(entry, "on_show")
  if host:is_open() then host:refresh() else host:open() end
end

local function find(id)
  for _, entry in ipairs(tabs) do if entry.name == id then return entry end end
end

tabs = Registry.new(function()
  if active then select_tab(find(active.name)) end
end)

-- `tab`: id, label, lines(width, max_rows), order?, on_show?, on_hide?.
-- Removing an override restores the previous tab, even while visible.
function M.tab(tab)
  assert(type(tab.label) == "string" and type(tab.lines) == "function", "expected a tab label and lines function")
  local reg = tabs:add({ name = tab.id, tab = tab, order = tab.order })
  if saved.tab == tab.id and not active then
    smelt.timer.after(0, function()
      if saved.tab == tab.id and not active then select_tab(find(tab.id)) end
    end)
  end
  return reg
end

function M.toggle(id)
  local entry = find(id)
  if entry then select_tab(entry ~= active and entry or nil) end
end

return M
