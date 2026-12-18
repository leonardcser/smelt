local width = smelt.text.width

local function display(item, opts)
  if opts.render and not (type(item) == "table" and item._synthetic) then
    item = opts.render(item)
  end
  if type(item) == "string" then item = { label = item } end
  assert(type(item) == "table" and type(item.label) == "string", "expected picker row or string")
  local prefix = item.prefix or opts.prefix or ""
  return {
    prefix = prefix, label = item.label, description = item.description,
    prefix_style = item.prefix_style or opts.prefix_style,
    label_style = item.label_style or opts.label_style,
    current = item.current == true,
    cells = width(prefix .. item.label) + (item.current == true and 1 or 0),
  }
end

-- Size from the first page. Scrolling never calls a provider's renderer for
-- the whole result set. A check uses one cell of the gap before descriptions.
local function rows(items, opts, size, limit)
  local labels, descriptions = 0, 0
  local page = {}
  for i = 1, math.min(#items, limit) do
    local row = display(items[i], opts)
    page[i] = row
    labels = math.max(labels, row.cells)
    if row.description then descriptions = math.max(descriptions, width(row.description) + 2) end
  end
  size:set_size(math.min(65535, 1 + labels + descriptions), math.max(1, #page))
  return setmetatable({}, {
    __len = function() return #items end,
    __index = function(_, i)
      local row = page[i] or display(items[i], opts)
      row.gap = (row.current and 1 or 2) + math.max(0, labels - row.cells)
      return row
    end,
  })
end

local function render(row, cols)
  local room = (cols or 0) - 1 - width(row.prefix)
  local check = row.current and room > 2
  local label = check and smelt.text.fit(row.label, room - 2, { pad = false }) or row.label
  local spans = {
    { text = " " }, { text = row.prefix, style = row.prefix_style },
    { text = label, style = row.label_style },
  }
  if check then spans[#spans + 1] = { text = " ✓", style = "SmeltSuccess" } end
  if row.description then
    spans[#spans + 1] = { text = string.rep(" ", row.gap) }
    spans[#spans + 1] = { text = row.description, style = { dim = true } }
  end
  return { spans = spans }
end

-- The popup owns the window. Callers own input, selection and acceptance.
return function(items, opts)
  local ui = smelt.ui
  local size = ui.sizer(1, 1)
  local spec = opts.rows or {}
  local function format(values) return rows(values, spec, size, opts.max_rows or 32) end
  local list = smelt.list.new({
    items = format(items), render = render,
    surface = opts.inert and "list_inert" or "list", pad_left = 0, pad_right = 0,
    reverse = opts.reverse, empty_text = " (no matches)",
  })
  local win = list:win()
  win:configure({ scrollbar = false })
  local ok, overlay = pcall(function()
    local leaf = ui.leaf(win, { size = size })
    local place = {}
    for k, v in pairs(opts.overlay) do place[k] = v end
    place.layout = leaf
    if opts.layout then place.layout = opts.layout(leaf) end
    place.width = place.width or "100%"
    place.modal, place.border = false, false
    return smelt.overlay.new(place)
  end)
  if not ok then win:close(); error(overlay, 0) end
  return list, overlay, format
end
