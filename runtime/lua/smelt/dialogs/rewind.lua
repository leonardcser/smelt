-- Built-in /rewind command. Reads bounded pages from the transcript index.

local glyphs = require("smelt.chrome.glyphs")
local kit = require("smelt.widgets.choices")

local TARGET = smelt.ui.declare("rewind")
local MUTED = { fg = "Comment" }

smelt.cmd.register("rewind", function(args)
  local restore_vim_insert = (args or ""):find("insert", 1, true) ~= nil or (smelt.vim.mode() == "insert")
  local quiet = (args or ""):find("quiet", 1, true) ~= nil
  local guard = smelt.guard({ "turn", "session", "history" })

  smelt.spawn(function()
    local cursors = {}
    local before = nil
    while guard:alive() do
      local busy = smelt.work.busy("loading rewind turns")
      local page, err = smelt.session.turns(before)
      busy:remove()
      if not guard:alive() then return end
      if not page then smelt.notify.error(err); return end
      local turns = page.turns
      if #turns == 0 then
        if not quiet then smelt.notify.error("nothing to rewind") end
        return
      end

      -- Oldest first, the present last and selected: rewinding goes up.
      local items, actions = {}, {}
      local function add(item, action)
        items[#items + 1] = item
        actions[#actions + 1] = action
      end
      if page.next_before then add({ label = { { text = glyphs.up .. " older turns", style = MUTED } } }, "older") end
      for _, turn in ipairs(turns) do add({ label = turn.label or "" }, turn.history_idx) end
      if #cursors > 0 then add({ label = { { text = glyphs.down .. " newer turns", style = MUTED } } }, "newer") end
      add({ label = { { text = "now " .. glyphs.sep .. " keep every turn", style = MUTED } } }, "current")

      local choices = kit.choices(items, {
        selected = #items,
        wrap = false,
        -- Digits only move the cursor. Enter confirms a destructive rewind.
        shortcuts = "select",
        on_submit = function(index)
          local dialog = smelt.dialog.current()
          if dialog then dialog:resolve({ index = index }) end
        end,
      })
      local picked = smelt.dialog.new({
        name = TARGET,
        kind = "sheet",
        title = "rewind",
        context = #turns == 1 and "1 turn" or (#turns .. " turns"),
        hints = { { "enter", "rewind" }, { "?", "keys" } },
        max_height = "70%",
        focus = choices:win(),
        panels = { { choices:node() } },
      }):wait()
      if not picked or not picked.index or not guard:alive() then return end
      local action = actions[picked.index]
      if action == "older" then
        cursors[#cursors + 1] = before or false
        before = page.next_before
      elseif action == "newer" then
        before = table.remove(cursors) or nil
      elseif action == "current" then
        if restore_vim_insert then smelt.vim.set_mode("insert") end
        return
      else
        smelt.session.rewind_to(action, { restore_vim_insert = restore_vim_insert })
        return
      end
    end
  end)
end, { desc = "rewind to a previous turn" })
