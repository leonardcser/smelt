-- The inspector: smelt's debug menu, one live HUD with a tab per registered
-- section. F12 opens it on the last shown tab or closes it. The open tab
-- survives `/reload`.

local hud = require("smelt.widgets.hud")
local pills = require("smelt.chrome.tabs")

local M = {}

-- `tab` is the open tab, `last` the one to open next.
local saved = smelt.state.get("inspector")
local Registry = require("smelt.ui.registry")
local tabs, active, host

local TITLE = "inspector "

smelt.keymap.scope("inspector", {
  description = "Inspector (debug menu)",
  actions = {
    next  = "Show the next tab",
    prev  = "Show the previous tab",
    close = "Close the inspector",
  },
  keys = {
    { "",  "<Tab>",   "next"  },
    { "",  "<S-Tab>", "prev"  },
    { "",  "<Esc>",   "close" },
    { "",  "<C-c>",   "close" },
    { "n", "q",       "close" },
  },
})

local ranges = {}

local function title()
  local list = {}
  for i, entry in ipairs(tabs) do list[i] = { name = entry.name, title = entry.tab.label } end
  local offset = smelt.text.width(TITLE)
  local parts
  parts, ranges = pills.spans(list, active and active.name, (host:width() or 60) - offset - 4)
  for _, range in ipairs(ranges) do range.first, range.last = range.first + offset, range.last + offset end
  table.insert(parts, 1, { text = TITLE, style = { fg = false } })
  return parts
end

local function call(entry, event)
  if not entry or not entry.tab[event] then return end
  local ok, err = pcall(entry.tab[event])
  if not ok then smelt.notify.error("inspector " .. entry.name .. "." .. event .. ": " .. tostring(err)) end
end

local function select_tab(entry)
  if entry == active then return end
  call(active, "on_hide")
  active = entry
  saved.tab = entry and entry.name
  if not entry then return host:close() end
  saved.last = entry.name
  call(entry, "on_show")
  if host:is_open() then host:refresh() else host:open() end
end

local function find(id)
  for i, entry in ipairs(tabs) do if entry.name == id then return entry, i end end
end

-- Show the tab `delta` places after the open one, wrapping around.
local function step(delta)
  local _, index = find(active.name)
  if index then select_tab(tabs[(index - 1 + delta) % #tabs + 1]) end
end

host = hud.host({
  name = "inspector", title = title, interval = 500,
  lines = function(w, rows) return active.tab.lines(w, rows) end,
  on_title_press = function(x)
    local entry = find(pills.at(ranges, x))
    if entry then select_tab(entry) end
  end,
  scope = "inspector",
  actions = {
    next = function() step(1) end,
    prev = function() step(-1) end,
    close = function() select_tab(nil) end,
  },
  hints = { { action = "next", label = "switch" }, { "esc", "close" } },
})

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

-- Open the inspector on tab `id` and focus it, or close it when it already
-- shows that tab. Without `id`, open the last shown tab or close.
function M.toggle(id)
  local entry
  if id then
    entry = find(id)
    if not entry then return end
    if entry == active then entry = nil end
  elseif not active then
    entry = find(saved.last) or tabs[1]
  end
  select_tab(entry)
  if entry then host:focus() end
end

smelt.keymap.set("", "<F12>", function() M.toggle() end, { description = "Open the inspector (debug menu)" })

return M
