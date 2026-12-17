-- Built-in tool-approval dialog. Override `smelt.confirm.open` in init.lua to
-- swap the default UI. Tool `preview` callbacks live in each tool's Lua definition.

local frame = require("smelt.chrome.frame")
local glyphs = require("smelt.chrome.glyphs")
local hints = require("smelt.chrome.hints")
local kit = require("smelt.widgets.choices")

local TARGET = smelt.ui.declare("confirm")

smelt.keymap.scope("confirm", {
  desc = "Tool approval dialog",
  extends = "dialog",
  actions = { cycle_mode = "Switch to the next agent mode and, once it settles, approve the calls it allows" },
  keys = { { "", "<S-Tab>", "cycle_mode" } },
})

local DENY = 2

-- Option labels and decision strings from the request payload. "deny" is
-- always option 2.
local function build_options(req)
  local items, decisions = {}, {}
  local function push(label, decision)
    items[#items + 1] = { label = label }
    decisions[#decisions + 1] = decision
  end

  push("allow once", "yes")
  push("deny", "no")
  -- Approves this tool up to the access this call needs, until the session ends.
  push("allow " .. req.tool_name .. " for this session", "session")
  -- Approves calls beneath this path up to the same access.
  if req.scope then push("allow " .. req.scope .. " for this session", "session_path") end

  return items, decisions
end

local function runs_command(req)
  return req.tool_name == "bash" or (req.args and type(req.args.command) == "string")
end

local function edited_file(req)
  return req.intent == "write" and req.args and (req.args.file_path or req.args.notebook_path)
end

-- A warning above the options when the request asks for more than the
-- sandbox or the project allows.
local function warning(req)
  if runs_command(req) then
    return req.access == "full" and "runs without the sandbox" or nil
  end
  if req.intent == "read" then return req.protected and ("reads protected " .. req.path) or nil end
  local file = edited_file(req)
  if file then
    if req.protected then return "writes protected " .. req.path end
    if req.access == "full" then return "writes outside the project" end
    return nil
  end
  if req.access == "full" then return "works outside the project" end
end

local function summary_text(summary_lines)
  local out = {}
  for _, line in ipairs(summary_lines or {}) do
    local parts = {}
    for _, span in ipairs(line) do
      if not span.title_suffix then parts[#parts + 1] = tostring(span.text or "") end
    end
    out[#out + 1] = table.concat(parts)
  end
  return table.concat(out, "\n")
end

-- The subject of the call, first and prominent: the tool, then the command
-- or the tool's summary, then the agent's description of it, muted. The
-- sheet has no title: this line says what is decided.
local function header_lines(req)
  local args = req.args or {}
  local subject = runs_command(req) and args.command or summary_text(req.summary)
  local syntax = req.tool_name == "bash" and "bash" or nil
  local lines = {}
  for line in (tostring(subject or "") .. "\n"):gmatch("([^\n]*)\n") do
    lines[#lines + 1] = { { text = line, syntax = syntax, style = { fg = false, bold = true } } }
  end
  if lines[1] then
    table.insert(lines[1], 1, { text = req.tool_name .. ": ", style = kit.MUTED })
  end
  while #lines > 1 and lines[#lines][1].text == "" do lines[#lines] = nil end
  if #lines == 1 and lines[1][1].text == "" then lines = {} end
  local desc = args.description
  if type(desc) == "string" and desc ~= "" then
    lines[#lines + 1] = { { text = desc, style = kit.MUTED } }
  end
  return lines
end

-- Drive the bundled tool-permission confirm dialog for `handle_id`.
-- Reads the matching request out of the `confirm_requested` signal, builds
-- the header + preview + option leaves, dispatches the user's choice
-- through the bundled host bridge. Bails when no matching request is active
-- (e.g. a newer prompt has superseded it). The host calls this
-- override point; plugins may replace it but should not invoke it directly.
---@type fun(handle_id: string): nil
function smelt.confirm.open(handle_id)
  -- Bail if the signal doesn't match this handle; a newer request may have
  -- replaced it before this dialog opened.
  local req = smelt.signal.get("confirm_requested")
  if not req or req.handle_id ~= handle_id then return end

  local preview_buf = smelt.buf.new({ readonly = true })
  __smelt_internal.confirm.__render_preview(preview_buf, handle_id, frame.body_width("sheet", { blocks_agent = true }))
  local first_preview = preview_buf:line(1)
  local has_preview = first_preview ~= nil and first_preview ~= ""

  local items, decisions = build_options(req)
  local warn = warning(req)

  local header_leaf = kit.text(header_lines(req))
  local preview_leaf = has_preview
    and smelt.ui.text({ buf = preview_buf, wrap = false, pad_left = 0, pad_right = 0 }) or nil
  local warning_leaf = warn and kit.text({ { { text = glyphs.warn .. " " .. warn, style = { fg = "WarningMsg" } } } })

  -- Reason input is built first so the options' on_submit can read its
  -- text when the user decides with text already typed.
  local reason = smelt.input.new({
    placeholder = "add a reason" .. glyphs.ell,
    pad_left = 1, pad_right = 1, scrollbar = false, wrap = true,
  })
  local reason_leaf = reason:win()

  local resolved = false
  local function close_with(idx, message)
    if resolved then return end
    resolved = true
    __smelt_internal.confirm.__resolve(handle_id, decisions[idx] or "no", message)
  end

  local function current_reason()
    local text = reason:text()
    return text ~= "" and text or nil
  end

  local options = kit.decision(items, {
    subject = header_leaf,
    preview = preview_leaf,
    on_submit = function(index)
      close_with(index, current_reason())
      local dialog = smelt.dialog.current()
      if dialog then dialog:close() end
    end,
  })
  local options_leaf = options:win()

  -- A reason is most often why not, so starting one picks "deny". The choice
  -- stays the user's: the arrows move it, and later typing leaves it alone.
  local has_reason = false
  local function sync_reason()
    local had = has_reason
    has_reason = current_reason() ~= nil
    if has_reason and not had then options:set_cursor(DENY) end
    hints.refresh()
  end
  reason_leaf:on("text_changed", sync_reason)
  local function current_hints()
    if not reason_leaf:focused() then return { { "enter", "choose" }, { "tab", "reason" }, { "?", "keys" } } end
    return { { "enter", items[options:cursor()].label }, { "esc", "options" } }
  end

  local panels = { { header_leaf } }
  if preview_leaf then
    panels[#panels + 1] = { smelt.ui.frame(smelt.ui.leaf(preview_leaf), { border = { style = "dashed", top = "SmeltSeparator", bottom = "SmeltSeparator" } }) }
  end

  -- Every row fits its content. When the sheet runs out of room the largest,
  -- the preview, shrinks and scrolls first, and at one row each the last rows
  -- go first. The dashed rule under a preview already sets the options apart.
  local function under_preview(node)
    return has_preview and { node, height = "fit" } or kit.spaced(node)
  end
  local rows = { { smelt.ui.slot(TARGET, { panels = panels }), height = "fit" } }
  if warning_leaf then
    rows[#rows + 1] = under_preview(smelt.ui.leaf(warning_leaf))
    rows[#rows + 1] = { options:node(), height = "fit" }
  else
    rows[#rows + 1] = under_preview(options:node())
  end
  rows[#rows + 1] = kit.spaced(smelt.ui.leaf(reason_leaf))

  local resolved_reg
  local handle = smelt.dialog.new({
    name = TARGET,
    kind = "sheet",
    title = options:title(),
    hints = current_hints,
    on_close = function()
      if resolved_reg then resolved_reg:remove() end
    end,
    blocks_agent = true,
    max_height   = "fill",
    min_height   = 0,
    layout = smelt.ui.vbox(rows),
    focus = options_leaf,
    scope = "confirm",
    actions = {
      cycle_mode = function() smelt.mode.cycle() end,
    },
    on_dismiss = function(dialog)
      close_with(DENY, nil)
      dialog:close()
    end,
  })

  -- The preview is laid out at the terminal width and carries its own
  -- gutter, so it takes the full sheet width. Its scrollbar column shows
  -- only when the sheet cut it short.
  if preview_leaf then
    local function fit_preview()
      local scroll = preview_leaf:scroll()
      preview_leaf:configure({ pad_left = 0, pad_right = 0, scrollbar = scroll ~= nil and scroll.overflow == true })
    end
    fit_preview()
    preview_leaf:on("resized", fit_preview)
  end

  -- Tab from the options jumps into the reason input; Esc inside the
  -- input pops focus back to the options (instead of dismissing the
  -- dialog - that still works from the options). Enter in the input
  -- submits the highlighted option. Scoping all three per window means
  -- typing in the input only ever does the configured action.
  options_leaf:key("tab", function() reason_leaf:focus() end)
  for _, win in ipairs({ options_leaf, reason_leaf }) do win:on("focus", hints.refresh) end
  reason_leaf:key("esc", function() options_leaf:focus() end)
  reason_leaf:key("enter", function()
    if not options:can_submit(reason_leaf) then return end
    sync_reason()
    options:submit()
  end)

  resolved_reg = smelt.events.on("confirm_resolved", function(event)
    if event.handle_id == handle_id then
      resolved = true
      handle:close()
    end
  end)
  return handle
end
