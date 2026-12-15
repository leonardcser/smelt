-- Centered modal overlay with horizontal action buttons.

local M = {}

smelt.keymap.scope("modal", {
  desc = "Centered modals with action buttons",
  actions = {
    submit = "Choose the selected button",
    prev   = "Select the previous button",
    next   = "Select the next button",
    close  = "Close the modal",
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

local NS_ACTION_LABEL = smelt.ns("smelt.modal.action.label")
local NS_ACTION_DISABLED = smelt.ns("smelt.modal.action.disabled")

local function normalize_lines(lines)
  if type(lines) == "string" then return { { { text = lines } } } end
  if type(lines) ~= "table" then return {} end
  local out = {}
  for i, line in ipairs(lines) do
    if type(line) == "string" then
      out[i] = { { text = line } }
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

local function render_actions(buf, actions, selected, width)
  local parts = {}
  local spans = {}
  local total = 0
  for i, action in ipairs(actions) do
    local label = " " .. tostring(action.label or "") .. " "
    parts[i] = label
    total = total + #label
  end
  local gap = #actions > 1 and 3 or 0
  total = total + gap * math.max(#actions - 1, 0)
  local pad = math.max(0, math.floor(((tonumber(width) or total) - total) / 2))
  local line = string.rep(" ", pad)
  local col = pad
  for i, label in ipairs(parts) do
    if i > 1 then
      line = line .. string.rep(" ", gap)
      col = col + gap
    end
    local start_col = col
    line = line .. label
    col = col + #label
    spans[i] = { start_col = start_col, end_col = col, disabled = actions[i].disabled == true }
  end

  buf:set_lines({ line }):clear_ns(NS_ACTION_LABEL):clear_ns(NS_ACTION_DISABLED)
  for i, item in ipairs(spans) do
    if item.disabled then
      buf:mark(NS_ACTION_DISABLED, 1, item.start_col, { end_col = item.end_col, style = { dim = true } })
    else
      local mark = {
        end_col = item.end_col,
        style = { fg = "Normal", bg = "CursorLine" },
      }
      if i == selected then
        mark.style.reverse = true
        mark.style.bold = true
      end
      buf:mark(NS_ACTION_LABEL, 1, item.start_col, mark)
    end
  end
end

function M.open(opts)
  opts = opts or {}
  local actions = normalize_actions(opts.actions)
  local body_buf = smelt.buf.new({ readonly = true })
  body_buf:set_lines(normalize_lines(opts.lines or opts.body or ""))

  local actions_buf = smelt.buf.new()
  local selected = tonumber(opts.selected or 1) or 1
  if selected < 1 then selected = 1 end
  if selected > #actions then selected = #actions end
  local action_width = opts.action_width or ((type(opts.width) == "number" and opts.width - 4) or 52)
  render_actions(actions_buf, actions, selected, action_width)

  local body = smelt.win.new(body_buf, {
    surface = "readonly_text",
    wrap = true,
    hide_cursor = true,
    scrollbar = false,
  })
  local action_leaf = smelt.win.new(actions_buf, {
    surface = "readonly_text",
    hide_cursor = true,
    scrollbar = false,
  })
  local spacer_buf = smelt.buf.new({ readonly = true })
  spacer_buf:set_lines({ "" })
  local spacer = smelt.win.new(spacer_buf, {
    surface = "readonly_text",
    hide_cursor = true,
    scrollbar = false,
  })

  local function select_action(index)
    selected = (index - 1) % #actions + 1
    render_actions(actions_buf, actions, selected, action_width)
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
  panels[#panels + 1] = { smelt.ui.leaf(spacer), height = 1 }
  panels[#panels + 1] = { smelt.ui.leaf(action_leaf), height = 1 }
  local layout = smelt.ui.frame(smelt.ui.vbox(panels), { padding = 1 })

  return smelt.dialog.new({
    placement = "center", title = opts.title,
    border = opts.border or { all = "Normal" },
    blocks_agent = opts.blocks_agent or false,
    width = opts.width or 56, height = opts.height or "fit",
    layout = layout, focus = action_leaf, on_close = opts.on_close,
    scope = "modal", actions = {
      submit = submit,
      prev = function() select_action(selected - 1) end,
      next = function() select_action(selected + 1) end,
    },
  })
end

return M
