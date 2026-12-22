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

-- `find` supplies sorted, disjoint byte ranges covering whole graphemes.
local function marked(text, style, hits, pos, runs)
  pos, runs = pos or 0, runs or {}
  for _, hit in ipairs(hits) do
    if pos < hit[1] then runs[#runs + 1] = { text = text:sub(pos + 1, hit[1]), style = style } end
    if pos < hit[2] then
      runs[#runs + 1] = { text = text:sub(math.max(pos, hit[1]) + 1, hit[2]), style = "SmeltMatch" }
      pos = hit[2]
    end
  end
  if pos < #text then runs[#runs + 1] = { text = text:sub(pos + 1), style = style } end
  return runs
end

-- Match before clipping. Reserve space for the first hit, shortening the
-- prefix if necessary. Only paint changes; the accepted text stays intact.
function M.matched(text, style, find, room, cut)
  if room and room <= 0 then return {} end
  local hits = find(text)
  if not room or width(text) <= room then return marked(text, style, hits) end
  if cut == "left" then
    -- Keep the basename and, if it would be clipped, the first hit.
    local budget = room - width(glyphs.ell)
    local tail = M.tail(text, budget)
    local first, prefix = hits[1], {}
    if first and first[1] < #text - #tail then
      local hit = text:sub(first[1] + 1, first[2])
      budget = budget - width(hit)
      if budget <= 0 then return M.cut({ { text = hit, style = "SmeltMatch" } }, room) end
      prefix[1] = { text = hit, style = "SmeltMatch" }
      tail = M.tail(text, budget)
    end
    prefix[#prefix + 1] = { text = glyphs.ell, style = style }
    return marked(text, style, hits, #text - #tail, prefix)
  end
  local runs = marked(text, style, hits)
  if runs[2] and runs[2].style == "SmeltMatch" then
    local prefix = math.max(0, room - width_of(runs[2].text) - width_of(glyphs.ell))
    runs[1].text = smelt.text.fit(runs[1].text, prefix, { pad = false, suffix = glyphs.ell })
  end
  return M.cut(runs, room)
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
  return __smelt_internal.text.tail_cells(text, n)
end

-- A path as the user reads it: absolute, home as `~`. Unlike
-- `smelt.path.display`, never relative to the working directory.
function M.path(path)
  local home = smelt.path.expand("~")
  if path and path:sub(1, #home + 1) == home .. "/" then return "~" .. path:sub(#home + 1) end
  return path or ""
end

-- Lay out one list row in `width` cells. Cells: `{ text, style, w?, flex?,
-- align?, min?, nogap?, cut?, highlight? }`. `w` fixes a width, `flex` takes what is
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
    local runs
    if c.highlight then
      runs = M.matched(text, c.style, c.highlight, w, c.cut)
      text = M.text(runs)
    elseif width_of(text) > w then
      if c.cut == "left" then
        text = glyphs.ell .. M.tail(text, w - width_of(glyphs.ell))
        if w < width_of(glyphs.ell) then text = "" end
      else
        text = smelt.text.fit(text, w, { pad = false, suffix = w > 1 and glyphs.ell or "" })
      end
    end
    local pad = w - width_of(text)
    local right = c.align == "right"
    if right and pad > 0 then out[#out + 1] = { text = string.rep(" ", pad) } end
    if runs then
      for _, run in ipairs(runs) do out[#out + 1] = run end
    else
      out[#out + 1] = { text = text, style = c.style }
    end
    if not right and pad > 0 and (c.flex or c.w) and i < #shown then
      out[#out + 1] = { text = string.rep(" ", pad) }
    end
    used = used + w
  end
  return out
end

return M
