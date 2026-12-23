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
    local trimmed = smelt.text.trim(line)
    if trimmed ~= "" then
      if not find then return trimmed end
      -- Literal hits anywhere outrank a first-line abbreviation.
      local hits = #find(trimmed, true)
      if hits > score then best, score = trimmed, hits end
    end
  end
  return best
end

local is_open = false

local function open()
  if is_open then return end
  if __smelt_internal.prompt.history.count() == 0 then return end
  is_open = true
  smelt.spawn(function()
    local ok, r = pcall(function()
      local find
      return smelt.picker.new({
        name = TARGET,
        placement = "prompt_docked",
        limit = RESULT_LIMIT,
        provider = function(query, limit)
          find = search.history(query)
          local hits = smelt.prompt.history.search(query, limit)
          -- Load only the entries the picker reads.
          local items = setmetatable({}, {
            __len = function() return #hits end,
            __index = function(rows, i)
              if not hits[i] then return end
              rows[i] = { id = hits[i], label = smelt.prompt.history.entry(hits[i]) }
              return rows[i]
            end,
          })
          return { items = items, highlight = { label = find } }
        end,
        -- Label rows as displayed: a multiline prompt shows its best line.
        render = function(item) return { label = entry_label(item.label, find) } end,
      }):wait()
    end)
    if ok and r then smelt.prompt.set_text(r.item.label) end
    is_open = false
  end)
end

smelt.keymap.set("", "c-r", function()
  if smelt.vim.mode() == "normal" then return false end
  open()
end)

smelt.cmd.register("history", open, { description = "search prompt history" })
