-- Show possible next keys in a chord, from local to global bindings. Opt in with
-- `require("smelt.plugins.which_key")`.
--
-- Longer chords group under their next key above the prompt. A key that also
-- acts on its own, such as Esc, shows no list: it would cover the result.

local glyphs = require("smelt.chrome.glyphs")
local spans = require("smelt.widgets.spans")
local hud = require("smelt.widgets.hud")

local M = {}

local width = smelt.text.width
local GAP = 3
local MIN_COL = 26
local ROWS = 4

local function plural(n, word) return n .. " " .. word .. (n == 1 and "" or "s") end

-- One entry per next key, in the order `prefixes` sorts them.
local function entries(pending)
  local list, by_key = {}, {}
  for _, row in ipairs(smelt.keymap.prefixes(pending)) do
    local entry = by_key[row.key]
    if not entry then
      entry = { label = smelt.keymap.label(row.key) or row.key, longer = 0 }
      by_key[row.key] = entry
      list[#list + 1] = entry
    end
    if row.suffix == row.key then
      entry.description = hud.lower_first(row.description or "keymap")
    else
      entry.longer = entry.longer + 1
    end
  end
  return list
end

-- Whether `chord` has a binding of its own around focus.
local function acts(chord)
  local mode = smelt.keymap.mode()
  local scopes = smelt.keymap.active()
  scopes[#scopes + 1] = ""
  for _, scope in ipairs(scopes) do
    for _, row in ipairs(smelt.keymap.list({ scope = scope })) do
      if row.chord == chord and (row.mode == mode or row.mode == "" and mode ~= "t") then return true end
    end
  end
  return false
end

local function entry_spans(entry, key_w, w)
  local out = { { text = entry.label, style = { fg = false, bold = true } } }
  out[#out + 1] = { text = string.rep(" ", key_w - width(entry.label)) }
  local rest = {}
  if entry.description then rest[#rest + 1] = { text = entry.description } end
  if entry.longer > 0 then
    rest[#rest + 1] = { text = (entry.description and "  " or "") .. glyphs.more .. plural(entry.longer, "key"), style = { fg = "Comment" } }
  end
  for _, s in ipairs(spans.cut(rest, w - key_w)) do out[#out + 1] = s end
  return out
end

-- Always `ROWS` lines, or as many as fit, so the popup keeps its height from
-- one chord to the next. Entries flow down columns at least `MIN_COL` wide;
-- the last slot says how many more there are when not all of them fit.
local function lines(list, w, max_rows)
  local ncols = math.max(1, (w + GAP) // (MIN_COL + GAP))
  local rows = math.max(1, math.min(max_rows, ROWS))
  ncols = math.min(ncols, -(-#list // rows))
  local shown = math.min(#list, rows * ncols)
  if shown < #list then shown = shown - 1 end
  local col_w = (w - GAP * (ncols - 1)) // ncols
  local key_w = 0
  for _, e in ipairs(list) do key_w = math.max(key_w, width(e.label)) end
  key_w = key_w + 2
  local out = {}
  for y = 1, rows do
    local line = {}
    for c = 1, ncols do
      local i = (c - 1) * rows + y
      local cell
      if i <= shown then cell = entry_spans(list[i], key_w, col_w)
      elseif i == shown + 1 and shown < #list then
        cell = { { text = string.rep(" ", key_w) }, { text = glyphs.more .. (#list - shown) .. " more", style = { fg = "Comment" } } }
      end
      if cell then
        if c > 1 then line[#line + 1] = { text = string.rep(" ", math.max(0, (c - 1) * (col_w + GAP) - spans.width(line))) } end
        for _, s in ipairs(cell) do line[#line + 1] = s end
      end
    end
    out[y] = line
  end
  return out
end

local state = { list = {}, pending = "" }

local host = hud.host({
  name = "which_key",
  title = "keys",
  context = function() return state.label end,
  kind = "sheet",
  place = function()
    local target = smelt.transcript.win
    local rect = target:rect()
    return { mode = "overlay", anchor = "win", target = target, attach = "s",
      width = rect and rect.width or "100%", height = "fit" }
  end,
  lines = function(w, max_rows) return lines(state.list, w, max_rows) end,
})

local function update(pending)
  pending = pending or ""
  local list = pending ~= "" and not acts(pending) and entries(pending) or {}
  if #list == 0 then
    host:close()
    return
  end
  state.list, state.label = list, smelt.keymap.label(pending) or pending
  host:open()
  host:refresh()
end

function M.setup()
  if state.subscription then state.subscription:remove() end
  state.subscription = smelt.signal.on("keymap_pending", update)
  update(smelt.signal.get("keymap_pending"))
  return M
end

M.setup()

return M
