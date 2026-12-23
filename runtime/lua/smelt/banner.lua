-- Smelt logo art and rendering helpers. Pure data; no side effects.
-- Override `PALETTE`, `FIRE_PIXELS`, `WORDMARK_PIXELS` after require to
-- retheme, or `smelt.builtins.disable({ plugins = { "banner" } })` from
-- `early.lua` to drop the bundled splash/shutdown surface entirely.
--
-- Capital and lowercase keys in PALETTE both paint a pixel. `.` is
-- transparent. Two pixel rows pack into one terminal row via `▀` / `▄`.

local M = {}

M.PALETTE = {
	R = 124, -- dark red (outer flame edge)
	O = 202, -- red-orange
	o = 208, -- orange
	Y = 220, -- yellow (hot inner glow)
	W = 15, -- wordmark
	G = 244, -- wordmark shadow
}

M.LIGHT_PALETTE = {
	R = 124,
	O = 202,
	o = 208,
	Y = 220,
	W = 235, -- wordmark
	G = 250, -- wordmark shadow
}

function M.palette()
	if smelt.theme.current().light then return M.LIGHT_PALETTE end
	return M.PALETTE
end

-- 5-glyph "smelt" assembled from a 4-row pixel font with 1-pixel gaps.
M.WORDMARK_PIXELS = {
	"WWW.WWWWW.WWW.W..WWW",
	"WGG.WGWGW.WGG.W..GWG",
	"..W.W.W.W.W...W...W.",
	"WWW.W.W.W.WWW.WW..WW",
}

M.FIRE_PIXELS = {
	"......R.............",
	"......OO............",
	".....ROooOR.........",
	"....ROoYYoOR.RO.....",
	"...ROoYYYYYoOooO....",
	".ROooYYYYYYYoYYoOR..",
	"....................",
}

-- Compose fire above wordmark, both centered, with a leading blank row
-- when needed so pixel pairs align on cell-row boundaries.
function M.fire_wordmark(fire, wordmark)
	fire = fire or M.FIRE_PIXELS
	wordmark = wordmark or M.WORDMARK_PIXELS
	local fire_w, word_w = #fire[1], #wordmark[1]
	local width = math.max(fire_w, word_w)
	local function centered(row, row_w)
		local left = math.floor((width - row_w) / 2)
		return string.rep(".", left) .. row .. string.rep(".", width - left - row_w)
	end
	local rows = {}
	for _, row in ipairs(fire) do
		rows[#rows + 1] = centered(row, fire_w)
	end
	for _, row in ipairs(wordmark) do
		rows[#rows + 1] = centered(row, word_w)
	end
	if #rows % 2 == 1 then
		table.insert(rows, 1, string.rep(".", width))
	end
	return rows
end

M.LOGO_MARK_PIXELS = M.fire_wordmark()

function M.logo_mark_pixels(fire)
	return M.fire_wordmark(fire or M.FIRE_PIXELS, M.WORDMARK_PIXELS)
end

function M.logo_mark_size()
	return #M.LOGO_MARK_PIXELS[1], math.ceil(#M.LOGO_MARK_PIXELS / 2)
end

-- Paint a pixel grid into a `smelt.paint.Slice` using half-block glyphs.
function M.paint_pixels(slice, x0, y0, pixels, palette)
	palette = palette or M.palette()
	for y = 1, #pixels, 2 do
		local top = pixels[y]
		local bot = pixels[y + 1] or string.rep(".", #top)
		local row = y0 + math.floor((y - 1) / 2)
		for x = 1, #top do
			local fg = palette[top:sub(x, x)]
			local bg = palette[bot:sub(x, x)]
			local col = x0 + x - 1
			if fg and bg then
				slice:set(col, row, "▀", { fg = fg, bg = bg })
			elseif fg then
				slice:set(col, row, "▀", { fg = fg })
			elseif bg then
				slice:set(col, row, "▄", { fg = bg })
			end
		end
	end
end

-- Render a pixel grid to an ANSI-escape string for stdout.
function M.ansi_render(pixels, palette)
	palette = palette or M.palette()
	local out = {}
	for y = 1, #pixels, 2 do
		local top = pixels[y]
		local bot = pixels[y + 1] or string.rep(".", #top)
		local line = {}
		for x = 1, #top do
			local fg = palette[top:sub(x, x)]
			local bg = palette[bot:sub(x, x)]
			if not fg and not bg then
				line[#line + 1] = " "
			elseif fg and bg then
				line[#line + 1] = string.format("\27[38;5;%d;48;5;%dm▀\27[0m", fg, bg)
			elseif fg then
				line[#line + 1] = string.format("\27[38;5;%dm▀\27[0m", fg)
			else
				line[#line + 1] = string.format("\27[38;5;%dm▄\27[0m", bg)
			end
		end
		out[#out + 1] = table.concat(line)
	end
	return table.concat(out, "\n")
end

-- Named-source registry for the splash banner. Mirrors
-- `smelt.statusline:add`: each call by `name` replaces any prior
-- registration with the same name; the bundled banner plugin queries
-- every source each time it opens the splash, by ascending `order` and then
-- registration order. Each source returns one of:
--   * nil                                - contribute nothing
--   * string                             - one dim line
--   * { text?, style?, suffix? }         - one styled entry; `suffix`, a
--                                          string or spans, is appended to
--                                          the version row
--   * { entry, entry, ... }              - multiple styled entries
-- Returns a `Reg` whose `:remove()` drops the source.

local banner_sources = require("smelt.ui.registry").new()
local subtitles_changed = function() end

-- Set by the splash plugin to rebuild itself when subtitle lines change.
function M.on_subtitles_changed(fn)
	subtitles_changed = fn
end

--- Returns the subtitle lines and the spans of each source's `suffix`, in
--- source order, which follow the version on the first row.
function M.collect_subtitles()
	local sources = { table.unpack(banner_sources) }
	local lines, suffixes = {}, {}
	local function add(entry)
		local suffix = entry.suffix
		if type(suffix) == "table" and #suffix > 0 then
			suffixes[#suffixes + 1] = suffix
		elseif suffix and suffix ~= "" then
			suffixes[#suffixes + 1] = { { text = tostring(suffix), style = { dim = true } } }
		end
		if entry.text or entry.spans then
			lines[#lines + 1] = {
				text = entry.text and tostring(entry.text),
				spans = entry.spans,
				style = entry.style or { dim = true },
			}
		end
	end
	for _, source in ipairs(sources) do
		local ok, result = pcall(source.fn)
		if not ok then
			smelt.notify.error("banner.source: " .. tostring(result))
		elseif type(result) == "string" then
			if result ~= "" then add({ text = result }) end
		elseif type(result) == "table" then
			if result.text or result.spans or result.suffix then
				add(result)
			else
				for _, entry in ipairs(result) do
					if entry then add(entry) end
				end
			end
		end
	end
	return lines, suffixes
end

--- The text of a subtitle entry: its `text`, or its spans joined.
function M.entry_text(entry)
	if not entry.spans then
		return entry.text or ""
	end
	local parts = {}
	for _, span in ipairs(entry.spans) do
		parts[#parts + 1] = span.text
	end
	return table.concat(parts)
end

--- The version row: the build label, then each source's suffix spans.
function M.version_entry(version, suffixes)
	local muted = { fg = "Comment" }
	if #suffixes == 0 then
		return { text = version, style = muted }
	end
	local spans = { { text = version, style = muted } }
	for _, suffix in ipairs(suffixes) do
		spans[#spans + 1] = { text = " " }
		for _, span in ipairs(suffix) do
			spans[#spans + 1] = span
		end
	end
	return { spans = spans }
end

smelt.banner = smelt.banner or {}

--- A subtitle line under the banner logo.
---@class smelt.banner.Subtitle
---@field text? string Line text. Omit it to contribute only a `suffix`.
---@field style? smelt.Style|string Style of the line. Defaults to dim.
---@field spans? { text: string, style: smelt.Style|string? }[] Styled runs that make up the line, in place of `text`.
---@field suffix? string|{ text: string, style: smelt.Style|string? }[] Text or styled runs appended to the version row, e.g. `"→ v0.7.0  /upgrade"`. A string suffix is dim. Suffixes from several sources join in source order.

---@class smelt.banner.SourceOpts
---@field order? number Sources render by ascending order, then in registration order. Defaults to 0.

--- Add a named source of banner subtitle lines. `fn` runs whenever the banner is
--- built and returns nil, a string (one dim line), a `smelt.banner.Subtitle`, or
--- a list of them. A `suffix` extends the version row instead of adding a line.
--- Errors in `fn` are reported as notifications. Adding a
--- name that already exists replaces that source. Removing the returned `Reg`
--- restores the previous registration if it is still present.
---@tier ui_host
---@type fun(name: string, fn: fun(): string|smelt.banner.Subtitle|smelt.banner.Subtitle[]|nil, opts?: smelt.banner.SourceOpts): smelt.Reg
function smelt.banner.source(name, fn, opts)
	if type(name) ~= "string" or name == "" then
		error("smelt.banner.source: name must be a non-empty string", 2)
	end
	if type(fn) ~= "function" then
		error("smelt.banner.source: fn must be a function", 2)
	end
	opts = __smelt_internal.options("smelt.banner.SourceOpts", opts)
	return banner_sources:add({ name = name, fn = fn, order = opts.order or 0 })
end

--- Rebuild the banner after a source's lines changed, for sources whose lines
--- depend on asynchronous work.
---@tier ui_host
---@type fun()
function smelt.banner.refresh()
	subtitles_changed()
end

return M
