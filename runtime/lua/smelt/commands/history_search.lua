-- Ctrl+R reverse history search. Filterable picker over past prompts;
-- Enter or Tab puts the match in the prompt, Esc restores the previous text.

-- Rows requested per keystroke. Ranking runs over the whole history in Rust;
-- only the best matches cross into Lua and the picker.
local RESULT_LIMIT = 500
local TARGET = smelt.ui.declare("history_search", { host = "picker" })

local search = require("smelt.widgets.search")

-- Show the matching line of a multiline prompt; accept the full entry.
local function entry_label(entry, find)
  local best, score = "", -1
  for line in entry:gmatch("[^\r\n]+") do
    local trimmed = line:match("^%s*(.-)%s*$")
    if trimmed ~= "" then
      if not find then return trimmed end
      -- Literal hits anywhere outrank a first-line abbreviation.
      local hits = #find(trimmed, true)
      if hits > score then best, score = trimmed, hits end
    end
  end
  return best
end

-- The picker indexes only the ranked rows. Cache their labels for this search.
local function history_items(count)
  return setmetatable({}, {
    __len = function() return count end,
    __index = function(items, i)
      local entry = smelt.history.entry(i)
      if not entry then return nil end
      local item = { label = entry_label(entry), _entry = entry }
      items[i] = item
      return item
    end,
  })
end

local is_open = false

local function open()
  if is_open then return end
  local count = __smelt_internal.history.count()
  if count == 0 then return end
  is_open = true
  smelt.spawn(function()
    local ok, r = pcall(function()
      local find
      return smelt.picker.new({
        name = TARGET,
        items = history_items(count),
        placement = "prompt_docked",
        rank = function(_, query)
          find = search.history(query)
          return smelt.history.search(query, RESULT_LIMIT)
        end,
        render = function(item)
          local label = item.label
          if find and item._entry:find("[\r\n]") then label = entry_label(item._entry, find) end
          return { label = label, highlight = find }
        end,
      }):wait()
    end)
    if ok and r then smelt.prompt.set_text(r.item._entry or "") end
    is_open = false
  end)
end

smelt.keymap.set("", "c-r", function()
  if smelt.vim.mode() == "normal" then return false end
  open()
end)

smelt.cmd.register("history", open, { desc = "search prompt history" })
