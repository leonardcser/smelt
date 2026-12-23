-- Built-in /help command, F1 and `?` in dialogs: the keys of the focused
-- surface, innermost keymap scope first. `tab` switches to every key smelt
-- knows; `/help all` opens there.

local placement = require("smelt.chrome.placement")
local spans = require("smelt.widgets.spans")
local hints = require("smelt.chrome.hints")
local hud = require("smelt.widgets.hud")

local M = {}

local declare = smelt.ui.declare
local FOOTER = declare("help.footer")
declare("help", { host = "viewer", panels = { "body" } })

smelt.keymap.scope("help", {
  description = "Keys",
  extends = "dialog.viewer",
  actions = { toggle_all = "Switch between the focused surface's keys and all keys" },
  keys = { { "n", "<Tab>", "toggle_all" } },
})

-- Motion and editing scopes every text surface shares. The focused view
-- leaves them to the full list.
local SHARED = { editor = true, viewer = true, input = true }

local MODE_NAMES = { n = "normal", i = "insert", v = "visual", t = "terminal" }

-- What the prompt does with typed text, beyond its keys.
local TYPING = {
  title = "typing",
  entries = {
    { keys = { "/" }, description = "run a command" },
    { keys = { "@" }, description = "attach a file or URL" },
    { keys = { "!" }, description = "run a shell command" },
  },
}

-- `Editable text: plugin editor windows, and the prompt` reads `editable text`.
local function short_desc(scope)
  local desc = scope and scope.description or ""
  desc = desc:gsub(":.*$", ""):gsub("^The ", ""):gsub("^/", "/")
  return hud.lower_first(desc)
end

local function index()
  local by_name = {}
  for _, scope in ipairs(smelt.keymap.scopes()) do by_name[scope.name] = scope end
  return by_name
end

-- Each action `name` can run, mapped to its rank (declaration order, own
-- actions first) and to the scope that declares it.
local function actions_of(by_name, name)
  local ranks, owners, n = {}, {}, 0
  local scope = by_name[name]
  while scope do
    for _, action in ipairs(scope.actions) do
      if not ranks[action.name] then
        n = n + 1
        ranks[action.name], owners[action.name] = n, scope.name
      end
    end
    scope = scope.extends and by_name[scope.extends]
  end
  return ranks, owners
end

-- Text scopes take keys in Insert mode, everything else in Normal mode.
local function natural_mode(by_name, name)
  local scope = by_name[name]
  while scope do
    if scope.name == "editor" or scope.name == "input" then return "i" end
    scope = scope.extends and by_name[scope.extends]
  end
  return "n"
end

-- One entry per action of `scope` (or described global binding) with all
-- its keys. With Vim, keys of one mode note it; without, only the keys of
-- `mode` and those typed into a program show. `skip(action)` leaves actions out.
local function entries_for(by_name, scope, mode, skip)
  local vim = smelt.settings.vim
  local ranks = scope ~= "" and actions_of(by_name, scope) or {}
  local entries, by_target = {}, {}
  for _, row in ipairs(smelt.keymap.list({ scope = scope })) do
    local wanted = row.description and (vim or row.mode == "" or row.mode == mode or row.mode == "t")
    if wanted and not (row.action and skip and skip(row.action)) then
      local target = row.action or row.chord
      local entry = by_target[target]
      if not entry then
        entry = { description = hud.lower_first(row.description), keys = {}, seen = {}, rank = ranks[row.action] or math.huge, seq = #entries + 1 }
        by_target[target] = entry
        entries[#entries + 1] = entry
      end
      local label = smelt.keymap.label(row.chord) or row.chord
      if vim and row.mode ~= "" or row.mode == "t" then label = label .. " " .. MODE_NAMES[row.mode] end
      if not entry.seen[label] then
        entry.seen[label] = true
        entry.keys[#entry.keys + 1] = label
      end
    end
  end
  table.sort(entries, function(a, b)
    if a.rank ~= b.rank then return a.rank < b.rank end
    return a.seq < b.seq
  end)
  -- Plain keys before modified ones, short before long.
  for _, entry in ipairs(entries) do
    local order = {}
    for i, key in ipairs(entry.keys) do order[key] = i end
    table.sort(entry.keys, function(a, b)
      local ma, mb = a:find("+", 2, true) ~= nil, b:find("+", 2, true) ~= nil
      if ma ~= mb then return mb end
      if #a ~= #b then return #a < #b end
      return order[a] < order[b]
    end)
  end
  return entries
end

-- Where help opened: the scopes around focus, innermost first, and the mode.
local function focus()
  return { active = smelt.keymap.active(), mode = smelt.keymap.mode(), prompt = smelt.prompt.win:focused() }
end

-- Sections for the scopes around `at`. An action that several of them inherit
-- is listed once, in the innermost. The focused view leaves out shared motion
-- keys; `all` adds them, global keys and every other scope.
local function sections(at, all)
  local by_name = index()
  local mode, active, at_prompt = at.mode, at.active, at.prompt
  local out, listed, shown = {}, {}, {}
  if at_prompt then out[#out + 1] = TYPING end
  for _, name in ipairs(active) do
    listed[name] = true
    local _, owners = actions_of(by_name, name)
    local function skip(action)
      local owner = owners[action]
      return shown[action] == owner or not all and SHARED[owner] and owner ~= name
    end
    local entries = entries_for(by_name, name, mode, skip)
    for action, owner in pairs(owners) do
      if not skip(action) then shown[action] = owner end
    end
    if #entries > 0 then out[#out + 1] = { title = short_desc(by_name[name]), entries = entries } end
  end
  if all or at_prompt then
    local global = entries_for(by_name, "", mode)
    if #global > 0 then out[#out + 1] = { title = "anywhere", entries = global } end
  end
  if all then
    local rest = {}
    for name in pairs(by_name) do if not listed[name] then rest[#rest + 1] = name end end
    table.sort(rest)
    for _, name in ipairs(rest) do
      local entries = entries_for(by_name, name, natural_mode(by_name, name))
      if #entries > 0 then out[#out + 1] = { title = short_desc(by_name[name]), entries = entries } end
    end
  end
  return out, short_desc(by_name[active[1]] or { description = "prompt" })
end

-- ── Layout ───────────────────────────────────────────────────────────

local MIN_COL = 64
local KEY_SEP = " / "

-- Keys wrapped onto lines no wider than `w`, each line a list of keys.
-- A line that continues on the next ends with the separator.
local function key_lines(keys, w)
  local lines, i = {}, 1
  repeat
    local line, line_w = {}, 0
    local rest = smelt.text.width(table.concat(keys, KEY_SEP, i))
    local room = rest <= w and w or w - 2
    while i <= #keys do
      local next_w = line_w + (#line > 0 and #KEY_SEP or 0) + smelt.text.width(keys[i])
      if #line > 0 and next_w > room then break end
      line[#line + 1], line_w, i = keys[i], next_w, i + 1
    end
    line.more = i <= #keys
    lines[#lines + 1] = line
  until i > #keys
  return lines
end

local function key_spans(line)
  local out = {}
  for i, key in ipairs(line) do
    if i > 1 then out[#out + 1] = { text = KEY_SEP, style = { fg = "Comment" } } end
    out[#out + 1] = { text = key, style = { fg = false, bold = true } }
  end
  if line.more then out[#out + 1] = { text = " /", style = { fg = "Comment" } } end
  return out
end

-- Words of `text` wrapped onto lines no wider than `w`.
local function wrap(text, w)
  local lines, line = {}, nil
  for word in text:gmatch("%S+") do
    if line and smelt.text.width(line .. " " .. word) > w then
      lines[#lines + 1] = line
      line = nil
    end
    line = line and (line .. " " .. word) or word
  end
  lines[#lines + 1] = line or ""
  return lines
end

-- An entry's rows: keys in the key column, the description beside them,
-- each wrapping onto the rows below. With `brief`, only the keys that fit
-- on the first row show; the full list has the rest.
local function entry_rows(entry, key_w, desc_w, rows, brief)
  local keys = key_lines(entry.keys, key_w - 2)
  if brief then keys = { { table.unpack(keys[1]) } } end
  local desc = wrap(entry.description, math.max(8, desc_w))
  for i = 1, math.max(#keys, #desc) do
    local k, d = keys[i] or {}, desc[i] or ""
    rows[#rows + 1] = { spans = function()
      local out = key_spans(k)
      out[#out + 1] = { text = string.rep(" ", math.max(1, key_w - spans.width(out))) }
      out[#out + 1] = { text = d }
      return out
    end }
  end
end

local function render(list, width, all)
  local ncols = math.max(1, math.min(#list, (width + 3) // (MIN_COL + 3)))
  local col_w = (width - 3 * (ncols - 1)) // ncols
  local widest = 0
  for _, section in ipairs(list) do
    for _, entry in ipairs(section.entries) do
      widest = math.max(widest, smelt.text.width(table.concat(entry.keys, KEY_SEP)))
    end
  end
  local key_w = math.min(widest, math.max(8, col_w < 70 and col_w // 3 or col_w * 2 // 5)) + 2
  local blocks = {}
  for _, section in ipairs(list) do
    local rows = {}
    for _, entry in ipairs(section.entries) do entry_rows(entry, key_w, col_w - key_w, rows, not all) end
    blocks[#blocks + 1] = { title = section.title, rows = rows }
  end
  return hud.layout(blocks, width, nil, { min_col = MIN_COL })
end

-- ── View ─────────────────────────────────────────────────────────────

local active

function M.toggle(all)
  if active then
    active:close()
    return
  end
  local view = { all = all == true, at = focus() }
  view.sections, view.surface = sections(view.at, view.all)
  local buf = smelt.buf.new({ readonly = true })
  local win

  local function paint()
    local width = win and win:content_width() or (placement.term() - 8)
    buf:set_lines(render(view.sections, width, view.all))
  end

  local function body()
    win = smelt.ui.text({ buf = buf, interactive = true, wrap = false })
    win:configure({ hide_cursor = true })
    win:on("resized", paint)
    paint()
    return win
  end

  active = smelt.ui.show({
    name = "help",
    kind = "view", placement = "page",
    title = "keys",
    context = function() return view.all and "all" or view.surface end,
    hints = function() return { { action = "toggle_all", label = view.all and "this surface" or "all keys" }, { "esc", "close" } } end,
    scope = "help",
    actions = {
      toggle_all = function()
        view.all = not view.all
        view.sections = sections(view.at, view.all)
        paint()
        if win then win:set_scroll(1) end
        hints.refresh()
      end,
    },
    panels = {
      { body, name = "body", height = "fill" },
      { smelt.ui.slot(FOOTER), height = "fit" },
    },
    on_close = function() active = nil end,
  })
end

smelt.cmd.register("help", function(ctx)
  M.toggle(ctx.args[1] == "all")
end, { description = "show keybindings", args = { "[all]" } })
smelt.keymap.set("", "<F1>", function() M.toggle() end, { description = "Show keys" })

return M
