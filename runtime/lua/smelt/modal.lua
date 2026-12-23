-- A confirmation sheet: a few lines of text and a row of action buttons,
-- floating over whatever asked for it.
--
--   require("smelt.modal").open({
--     title = "delete session", context = "acme-shop",
--     lines = { "delete this session?" },
--     actions = { { label = "delete", value = "delete", danger = true }, "cancel" },
--     on_submit = function(value, action, index) ... end,
--   })
--
-- `lines` (or `body`): a string, or rows of strings or spans; the first row
-- reads as the question. `actions`: strings or `{ label, value?, id?,
-- disabled?, danger? }`; `danger` marks an action that destroys something.
-- `selected` picks the default button (1). `name` adds a contribution slot
-- between the text and the buttons. `hints` overrides the default hints.

local frame = require("smelt.chrome.frame")
local choices = require("smelt.widgets.choices")

local M = {}

smelt.keymap.scope("modal", {
  description = "Centered modals with action buttons",
  extends = "dialog",
  actions = {
    submit = "Choose the selected button",
    prev   = "Select the previous button",
    next   = "Select the next button",
  },
  keys = {
    { "",  "<CR>",    "submit" },
    { "",  "<Left>",  "prev"   },
    { "",  "<S-Tab>", "prev"   },
    { "",  "<Right>", "next"   },
    { "",  "<Tab>",   "next"   },
    { "",  "<Esc>",   "close"  },
    { "",  "<C-c>",   "close"  },
    { "n", "q",       "close"  },
  },
})

-- The first row is the question, in the normal color; later rows keep
-- their own styles.
local function normalize_lines(lines)
  if type(lines) == "string" then lines = { lines } end
  if type(lines) ~= "table" then return {} end
  local out = {}
  for i, line in ipairs(lines) do
    if type(line) == "string" then
      out[i] = { { text = line, style = i == 1 and { fg = false, bold = true } or choices.MUTED } }
    else
      out[i] = line
    end
  end
  return out
end

local function normalize_actions(actions)
  local out = {}
  for i, action in ipairs(actions or {}) do
    if type(action) == "string" then
      out[i] = { label = action }
    elseif type(action) == "table" then
      local copy = {}
      for k, v in pairs(action) do copy[k] = v end
      copy.label = copy.label or ""
      out[i] = copy
    end
  end
  if #out == 0 then out[1] = { label = "close", value = "close" } end
  return out
end

-- One row of buttons, left-aligned with the text above. The selected
-- button is filled with the text color, or red when destructive.
local function button_spans(actions, selected)
  local row = {}
  for i, action in ipairs(actions) do
    if i > 1 then row[#row + 1] = { text = "  " } end
    local look
    if action.disabled then
      look = { fg = "Comment", dim = true, bg = "SmeltRaisedBg" }
    elseif i == selected then
      look = { fg = action.danger and "ErrorMsg" or false, reverse = true, bold = true }
    else
      look = { fg = false, bg = "SmeltRaisedBg" }
    end
    row[#row + 1] = { text = " " .. tostring(action.label) .. " ", style = look }
  end
  return row
end

function M.open(opts)
  opts = opts or {}
  local actions = normalize_actions(opts.actions)
  local body = choices.text(normalize_lines(opts.lines or opts.body or ""))

  local selected = math.max(1, math.min(#actions, tonumber(opts.selected or 1) or 1))
  local buttons_buf = smelt.buf.new()
  -- A focusable row without text search, so `?` reaches the dialog.
  local buttons = smelt.win.new(buttons_buf, {
    surface = "list", cursor_line = false, hide_cursor = true, scrollbar = false, wrap = true,
    pad_left = frame.PAD, pad_right = frame.PAD,
  })
  local function render()
    buttons_buf:set_lines({ button_spans(actions, selected) })
  end
  render()

  local function select_action(index)
    selected = (index - 1) % #actions + 1
    render()
  end

  local function submit(dialog)
    local action = actions[selected]
    if not action or action.disabled then return end
    local value = action.value or action.id or selected
    dialog:resolve(value)
    if opts.on_submit then opts.on_submit(value, action, selected) end
  end

  local panels = { { smelt.ui.leaf(body), height = "fit" } }
  if opts.name then panels[#panels + 1] = { smelt.ui.slot(opts.name), height = "fit" } end
  panels[#panels + 1] = { choices.gap(), height = 1 }
  panels[#panels + 1] = { smelt.ui.leaf(buttons), height = "fit" }

  -- A modal floats over whatever asked for it, such as a picker.
  return smelt.dialog.new({
    kind = "sheet",
    placement = "center",
    title = opts.title,
    context = opts.context,
    hints = opts.hints or { { "enter", "choose" }, { "esc", "cancel" }, { "?", "keys" } },
    blocks_agent = opts.blocks_agent or false,
    layout = smelt.ui.vbox(panels),
    focus = buttons,
    on_close = opts.on_close,
    scope = "modal",
    actions = {
      submit = submit,
      prev = function() select_action(selected - 1) end,
      next = function() select_action(selected + 1) end,
    },
  })
end

return M
