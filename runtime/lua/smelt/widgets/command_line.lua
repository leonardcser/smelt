-- Ex and search share a single-line editor. The sigil is a gutter, never
-- part of the editable text or its undo history.
local open_rows = require("smelt.widgets.picker_rows")
local history = smelt.state.get("smelt.command_history")
local active

local function history_for(prefix, text)
  local key = prefix == ":" and text:match("^%s*!") and "!" or prefix
  history[key] = history[key] or {}
  return history[key]
end

local function candidates(query)
  local rows, names = {}, {}
  for _, cmd in ipairs(smelt.cmd.list()) do
    if not cmd.hidden then
      rows[#rows + 1] = { label = cmd.name, description = cmd.desc }
      names[#names + 1] = cmd.name
    end
  end
  if query == "" then return rows end
  local matches = {}
  for _, i in ipairs(smelt.fuzzy.rank(names, query)) do matches[#matches + 1] = rows[i] end
  return matches
end

local function complete(input)
  local typed = input:text()
  local items = candidates(typed)
  if #items == 0 then return end
  if #items == 1 then input:set_text(items[1].label); return end
  local list, overlay = open_rows(items, {
    inert = true, max_rows = 8,
    overlay = { name = "smelt.command_matches", anchor = "dock_bottom", above_rows = 1, z = 51 },
  })
  local win = list:win()
  local index = 0
  local menu = {}
  function menu.step(delta)
    -- The original query is an extra stop in the cycle.
    index = (index + delta) % (#items + 1)
    win:configure({ selection_highlight = index ~= 0 })
    list:set_cursor(index)
    input:set_text(index == 0 and typed or items[index].label)
  end
  function menu.close(revert)
    overlay:close()
    if revert then input:set_text(typed) end
  end
  menu.step(1)
  return menu
end

local function open(prefix)
  if active then return false end
  local search
  if prefix ~= ":" then
    search = smelt.vim.begin_search(prefix == "?")
    if not search then return false end
  end
  local input = smelt.input.new({
    name = "smelt.command_line", prefix = prefix, pad_left = 1, style = "SmeltStatusBg",
  })
  local win = input:win()
  local overlay, menu, browse
  local function close_menu(revert)
    if not menu then return false end
    menu.close(revert)
    menu = nil
    return true
  end
  local function finish(submit)
    if active ~= finish then return end
    active = nil
    local text = submit and input:text() or ""
    close_menu(false)
    overlay:close()
    if not submit or text == "" then
      if search then search:cancel() end
      return
    end
    local entries = history_for(prefix, text)
    if entries[#entries] ~= text then entries[#entries + 1] = text end
    if search then search:confirm(text) else smelt.cmd.run(":" .. text) end
  end
  local function navigate(delta)
    if menu then menu.step(delta); return end
    if not browse then
      if delta > 0 then return end
      local text = input:text()
      local entries = history_for(prefix, text)
      if #entries == 0 then return end
      browse = { entries = entries, index = #entries + 1, stash = text }
    end
    browse.index = math.max(1, browse.index + delta)
    local text = browse.entries[browse.index]
    if not text then text, browse = browse.stash, nil end
    input:set_text(text)
    if search then search:preview(text) end
  end
  local function dismiss()
    if not close_menu(true) then finish(false) end
  end
  local function step(delta)
    return function()
      if not menu then return false end
      menu.step(delta)
    end
  end
  local function close_empty()
    if input:text() ~= "" then return false end
    finish(false)
  end
  input:on("change", function()
    if active ~= finish then return end
    browse = nil
    close_menu(false)
    if search then search:preview(input:text()) end
  end)
  input:on("submit", function() finish(true) end)
  input:on("cancel", dismiss)
  overlay = smelt.overlay.new({
    layout = smelt.ui.leaf(win), modal = true, border = false, anchor = "dock_bottom",
    width = "100%", height = 1, on_close = function() finish(false) end,
  })
  win:scope("command_line", {
    previous = function() navigate(-1) end, next = function() navigate(1) end,
    complete = function()
      if menu then menu.step(1) elseif not search then menu = complete(input) end
    end,
    previous_match = step(-1), next_match = step(1), close_empty = close_empty,
    accept = function() return close_menu(false) end,
    revert = function() return close_menu(true) end,
    cancel = dismiss,
  })
  active = finish
  win:focus()
  return true
end

smelt.keymap.scope("command_line", {
  desc = "Command and search input",
  actions = {
    previous = "Previous history entry or match", next = "Next history entry or match",
    complete = "Complete a command", previous_match = "Previous match", next_match = "Next match",
    accept = "Keep completion", revert = "Restore query", close_empty = "Close empty input",
    cancel = "Cancel completion or input",
  },
  keys = {
    { "", "<Up>", "previous" }, { "", "<Down>", "next" }, { "", "<Tab>", "complete" },
    { "", "<S-Tab>", "previous_match" }, { "", "<C-p>", "previous_match" }, { "", "<C-k>", "previous_match" },
    { "", "<C-n>", "next_match" }, { "", "<C-j>", "next_match" },
    { "", "<C-y>", "accept" }, { "", "<C-e>", "revert" },
    { "", "<BS>", "close_empty" }, { "", "<C-w>", "close_empty" },
    { "", "<Esc>", "cancel" }, { "", "<C-c>", "cancel" },
  },
})

local function bind(key, action)
  return smelt.keymap.set("n", key, function()
    if not smelt.vim.command_mode() then return false end
    return action()
  end)
end

local function word(backward)
  -- Typing on a non-Vim transcript normally returns to the prompt.
  if smelt.transcript.win:focused() and not smelt.vim.mode() and not smelt.vim.search_active() then
    return false
  end
  return smelt.vim.search_word(backward)
end

--- Remove the default command input, search input and navigation bindings with `smelt.cmd.command_line:remove()`.
---@tier ui_host
---@type smelt.Reg
smelt.cmd.command_line = smelt.reg.compose(
  bind(":", function() return open(":") end),
  bind("/", function() return open("/") end),
  bind("?", function() return open("?") end),
  bind("n", function() return smelt.vim.repeat_search() end),
  bind("N", function() return smelt.vim.repeat_search(true) end),
  bind("*", function() return word(false) end),
  bind("#", function() return word(true) end),
  bind("<Esc>", function()
    if not smelt.vim.search_active() then return false end
    smelt.vim.clear_search()
  end),
  smelt.reg.new(function() if active then active(false) end end)
)
