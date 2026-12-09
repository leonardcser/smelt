-- Which-key style popup for pending Lua keymaps: the scopes around focus,
-- innermost first, then global bindings. Opt-in with
-- `require("smelt.plugins.which_key")`.
--
-- Shows the next key to press. Longer chords group under their first key.
-- A bigger popup shows more keys.

local M = {}

-- The popup and its options belong to this generation: config calls
-- `setup` again after every reload.
local state = {}

local DEFAULTS = {
	-- Popup width in cells, capped by the terminal.
	width = 64,
	-- Rows a column fills before the popup adds another column.
	rows = 12,
	-- Widest description before it is cut short.
	desc_width = 28,
	corner = "ne",
	row = 1,
	col = 2,
}

local PAD = 1
local GAP = 3
local HEADER_ROWS = 2
local MIN_DESC = 8

local STYLE = {
	pending = { fg = "SmeltAccent", bold = true },
	count = { fg = "Comment" },
	key = { fg = "SmeltAccent", bold = true },
	group = { fg = "SmeltAccent" },
	more = { fg = "Comment", dim = true },
}

local function opts()
	state.opts = state.opts or {}
	for k, v in pairs(DEFAULTS) do
		if state.opts[k] == nil then
			state.opts[k] = v
		end
	end
	return state.opts
end

local width = smelt.text.width

local function plural(n, word)
	return n .. " " .. word .. (n == 1 and "" or "s")
end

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
			entry.desc = row.desc or "keymap"
		else
			entry.longer = entry.longer + 1
		end
	end
	for _, entry in ipairs(list) do
		if entry.longer > 0 then
			local group = "+" .. plural(entry.longer, "keymap")
			entry.group = not entry.desc
			entry.desc = entry.desc and (entry.desc .. "  " .. group) or group
		end
		entry.key_w = width(entry.label)
		entry.desc_w = width(entry.desc)
	end
	return list
end

-- Entries `1..count` in columns `rows` tall, each as wide as its own widest
-- key and description, descriptions cut to `limit` cells.
local function columns(list, count, rows, limit)
	local cols = {}
	for first = 1, count, rows do
		local last = math.min(first + rows - 1, count)
		local key_w, desc_w = 1, 1
		for i = first, last do
			key_w = math.max(key_w, list[i].key_w)
			desc_w = math.max(desc_w, list[i].desc_w)
		end
		cols[#cols + 1] = { first = first, last = last, key_w = key_w, desc_w = math.min(desc_w, limit) }
	end
	return cols
end

local function span(cols)
	local w = 2 * PAD + GAP * math.max(#cols - 1, 0)
	for _, col in ipairs(cols) do
		w = w + col.key_w + 2 + col.desc_w
	end
	return w
end

-- Lay `list` out in columns `rows` tall within `width`. Descriptions shrink
-- first; when even short ones do not fit, trailing entries give way to a
-- "more" note in the last slot. Returns the columns and the entries shown.
local function plan(list, width, rows)
	local n = #list
	for ncols = -(-n // rows), 1, -1 do
		local count = math.min(n, ncols * rows)
		if count < n then
			count = count - 1
		end
		for limit = opts().desc_width, MIN_DESC, -1 do
			local cols = columns(list, count, rows, limit)
			if span(cols) <= width then
				return cols, count
			end
		end
	end
	local count = rows < n and rows - 1 or n
	return columns(list, count, rows, MIN_DESC), count
end

-- The size that shows every entry. The width depends only on the terminal,
-- so the frame stays put from chord to chord; the height is columns of up
-- to `rows` entries, taller only when they do not fit side by side.
local function natural_size(list, term)
	local n = #list
	local w = math.max(math.min(opts().width, term.width - 4), 1)
	local max_rows = math.max(1, term.height * 2 // 3 - HEADER_ROWS)
	local rows = math.min(n, opts().rows, max_rows)
	local cols, count = plan(list, w, rows)
	while count < n and rows < max_rows do
		rows = rows + 1
		cols, count = plan(list, w, rows)
	end
	local used = cols[1] and cols[1].last - cols[1].first + 1 or 1
	return w, used + HEADER_ROWS
end

-- Size the popup for the current entries. Within a chord it only grows, so
-- the frame holds still as keys are typed; a new terminal size starts over.
local function fit(term)
	local w, h = natural_size(state.entries, term)
	if state.term and state.term.width == term.width and state.term.height == term.height then
		local cur_w, cur_h = state.size:get()
		w, h = math.max(w, cur_w), math.max(h, cur_h)
	end
	state.term = { width = term.width, height = term.height }
	state.size:set(w, h)
end

local function draw(slice, ctx)
	local list = state.entries
	if not list then
		return
	end
	if state.term.width ~= ctx.terminal_width or state.term.height ~= ctx.terminal_height then
		fit({ width = ctx.terminal_width, height = ctx.terminal_height })
	end
	local w, h = slice:width(), slice:height()

	local x = slice:put_str(PAD, 0, state.label, STYLE.pending)
	slice:put_str(x + 2, 0, plural(#list, "key"), STYLE.count)

	local rows = h - HEADER_ROWS
	if rows < 1 then
		return
	end
	local cols, shown = plan(list, w, rows)
	x = PAD
	for _, col in ipairs(cols) do
		for i = col.first, col.last do
			local entry = list[i]
			local y = HEADER_ROWS + i - col.first
			slice:put_str(x + col.key_w - entry.key_w, y, entry.label, STYLE.key)
			local desc = smelt.text.truncate_cells(entry.desc, col.desc_w)
			slice:put_str(x + col.key_w + 2, y, desc, entry.group and STYLE.group or nil)
		end
		x = x + col.key_w + 2 + col.desc_w + GAP
	end
	if shown < #list then
		local last = cols[#cols]
		local y = HEADER_ROWS + shown % rows
		if last and shown % rows ~= 0 then
			x = x - GAP - last.desc_w
		end
		slice:put_str(x, y, "+" .. (#list - shown) .. " more", STYLE.more)
	end
end

local function close()
	if state.overlay then
		state.overlay:close()
		state.overlay = nil
	end
	if state.paint then
		state.paint:remove()
		state.paint = nil
	end
	state.entries = nil
	state.term = nil
end

local function open()
	local cfg = opts()
	state.size = smelt.ui.layout.measure(1, 1)
	state.paint = smelt.paint.register(draw, { name = "smelt.which_key.paint" })
	state.overlay = smelt.overlay.new({
		name = "which_key",
		anchor = "screen_at",
		corner = cfg.corner,
		row = cfg.row,
		col = cfg.col,
		border = { all = "Comment" },
		modal = false,
		blocks_agent = false,
		draggable = true,
		resizable = true,
		layout = smelt.ui.layout.leaf(state.paint, { measure = state.size }),
	})
end

local function update(pending)
	pending = pending or ""
	local list = pending ~= "" and entries(pending) or {}
	if #list == 0 then
		close()
		return
	end
	if not state.overlay then
		open()
	end
	state.entries = list
	state.label = smelt.keymap.label(pending) or pending
	fit(smelt.ui.size())
	state.paint:invalidate()
end

function M.setup(user_opts)
	local cfg = opts()
	for k, v in pairs(user_opts or {}) do
		cfg[k] = v
	end
	if state.subscription then
		state.subscription:remove()
	end
	close()
	state.subscription = smelt.signal.subscribe("keymap_pending", update)
	update(smelt.signal.get("keymap_pending"))
	return M
end

M.setup()

return M
