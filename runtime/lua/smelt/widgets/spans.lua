-- Styled spans: `{ text, style }` runs that rows and paint leaves are built
-- from. Helpers to measure, cut, lay out and paint them.

local glyphs = require("smelt.chrome.glyphs")

local M = {}

local width = smelt.text.width
local function width_of(text) return width(text or "") end

function M.width(spans)
  local n = 0
  for _, s in ipairs(spans) do n = n + width(s.text) end
  return n
end

-- `value` as spans: nil or "" as none, a string in `style`, one span, a
-- list of spans and strings, or a function returning any of these.
function M.of(value, style)
  if value == nil or value == "" then return {} end
  if type(value) == "function" then value = value() end
  if value == nil or value == "" then return {} end
  if type(value) == "string" then return { { text = value, style = style } } end
  if value.text then value = { value } end
  local out = {}
  for i, s in ipairs(value) do
    if type(s) == "string" then
      out[i] = { text = s, style = style }
    elseif style and s.style == nil then
      local copy = { style = style }
      for k, v in pairs(s) do copy[k] = v end
      out[i] = copy
    else
      out[i] = s
    end
  end
  return out
end

-- Cut spans to `max` cells, ending with an ellipsis when cut.
function M.cut(spans, max)
  if M.width(spans) <= max then return spans end
  local out, used = {}, 0
  local ell = glyphs.ell
  local room = math.max(0, max - width(ell))
  for _, s in ipairs(spans) do
    local w = width(s.text)
    if used + w <= room then
      out[#out + 1] = s
      used = used + w
    else
      local text = smelt.text.fit(s.text, room - used, { pad = false, suffix = "" })
      if text ~= "" then
        local part = {}
        for k, v in pairs(s) do part[k] = v end
        part.text = text
        out[#out + 1] = part
      end
      break
    end
  end
  if max > 0 then out[#out + 1] = { text = max >= width(ell) and ell or "", style = { fg = "Comment" } } end
  return out
end

-- Plain text of spans, for lists that need `text` beside `spans`.
function M.text(spans)
  local out = {}
  for i, s in ipairs(spans) do out[i] = s.text end
  return table.concat(out)
end

-- Paint `spans` on `slice` at `x, y`, each style layered over `base`.
-- Returns the column after the last span.
function M.put(slice, x, y, spans, base)
  for _, s in ipairs(spans) do
    local style = s.style
    if base then
      if type(style) == "table" then
        local merged = {}
        for k, v in pairs(base) do merged[k] = v end
        for k, v in pairs(style) do merged[k] = v end
        style = merged
      elseif style == nil then
        style = base
      end
    end
    x = slice:put_str(x, y, s.text, style)
  end
  return x
end

-- The last `n` cells of `text`.
function M.tail(text, n)
  if n <= 0 then return "" end
  local chars = {}
  for _, c in utf8.codes(text) do chars[#chars + 1] = utf8.char(c) end
  local out, w = {}, 0
  for i = #chars, 1, -1 do
    local cw = width_of(chars[i])
    if w + cw > n then break end
    table.insert(out, 1, chars[i])
    w = w + cw
  end
  return table.concat(out)
end

-- A path as the user reads it: absolute, home as `~`. Unlike
-- `smelt.path.display`, never relative to the working directory.
function M.path(path)
  local home = smelt.path.expand("~")
  if path and path:sub(1, #home + 1) == home .. "/" then return "~" .. path:sub(#home + 1) end
  return path or ""
end

-- Lay out one list row in `width` cells. Cells: `{ text, style, w?, flex?,
-- align?, min?, nogap?, cut? }`. `w` fixes a width, `flex` takes what is
-- left (cut with an ellipsis, or from the left with `cut = "left"` for
-- paths), `min` drops the cell below that row width. Cells are separated by
-- `gap` (default 2).
function M.cells(width, cells, gap)
  gap = gap or 2
  local shown = {}
  for _, c in ipairs(cells) do
    if not c.min or width >= c.min then shown[#shown + 1] = c end
  end
  local fixed, flex = 0, nil
  for i, c in ipairs(shown) do
    if c.flex then flex = c
    else c._w = c.w or width_of(c.text); fixed = fixed + c._w end
    if i > 1 then fixed = fixed + (c.nogap and 0 or gap) end
  end
  if flex then flex._w = math.max(0, width - fixed) end
  local out, used = {}, 0
  for i, c in ipairs(shown) do
    if i > 1 and not c.nogap then out[#out + 1] = { text = string.rep(" ", gap) }; used = used + gap end
    local w = math.max(0, math.min(c._w, width - used))
    local text = c.text or ""
    if width_of(text) > w then
      if c.cut == "left" then
        text = glyphs.ell .. M.tail(text, w - width_of(glyphs.ell))
        if w < width_of(glyphs.ell) then text = "" end
      else
        text = smelt.text.fit(text, w, { pad = false, suffix = w > 1 and glyphs.ell or "" })
      end
    end
    local pad = w - width_of(text)
    if c.align == "right" then
      if pad > 0 then out[#out + 1] = { text = string.rep(" ", pad) } end
      out[#out + 1] = { text = text, style = c.style }
    else
      out[#out + 1] = { text = text, style = c.style }
      if pad > 0 and (c.flex or c.w) and i < #shown then out[#out + 1] = { text = string.rep(" ", pad) } end
    end
    used = used + w
  end
  return out
end

return M
