-- Empty-state logo decoration + shutdown logo/resume-hint banner.
--
-- The splash is a non-focusable transcript decoration centered inside the
-- transcript on zero-message sessions; it tears down on the first turn. The fire
-- ignites at launch, and burns whenever the logo is pressed. On clean shutdown
-- the same logo + dimmed version + resume hint print to the scrollback.
--
-- The version label is a real buffer so users can select / copy it. Art
-- lives in `smelt.banner` - override `FIRE_PIXELS` / `WORDMARK_PIXELS` /
-- `PALETTE` to retheme, or disable this module via
-- `smelt.builtins.disable({ plugins = { "banner" } })` in `early.lua`.

local banner = require("smelt.banner")

local state = {
	decoration = nil,
	paint = nil,
	version_buf = nil,
	version_win = nil,
	timer = nil,
	sim = nil,
	fire_pixels = nil,
	held = false,
}

local FIRE_HEADROOM = 4
local SIM_TOP_PAD = FIRE_HEADROOM * 2
local SIM_RAMP_TICKS = 10
local SIM_COOLDOWN_TICKS = 8
local SIM_DELAY_MS = 52
local IGNITE_START_DELAY_MS = 40
local IGNITE_END_DELAY_MS = 70
local IGNITE_TICKS = 11
local IGNITE_SETTLED = 0.85
local IGNITE_SETTLED_DIFF = 6
local IGNITE_FREE_TICKS = 2
local IGNITE_SPREAD_PER_TICK = 0.08

local HEAT = { R = 0.28, O = 0.48, o = 0.66, Y = 0.9 }

local function heat_for(ch)
	return HEAT[ch] or 0
end

local function char_for_heat(v)
	if v > 0.8 then
		return "Y"
	end
	if v > 0.6 then
		return "o"
	end
	if v > 0.38 then
		return "O"
	end
	if v > 0.18 then
		return "R"
	end
	return "."
end

local function fire_width()
	return #banner.FIRE_PIXELS[1]
end

local function fire_height()
	return SIM_TOP_PAD + #banner.FIRE_PIXELS
end

local function canonical_row(y)
	local row = banner.FIRE_PIXELS[y - SIM_TOP_PAD]
	if row then
		return row
	end
	return string.rep(".", fire_width())
end

local function canonical_heat()
	local heat = {}
	for y = 1, fire_height() do
		local row = canonical_row(y)
		heat[y] = {}
		for x = 1, #row do
			heat[y][x] = heat_for(row:sub(x, x))
		end
	end
	return heat
end

local function seeded_sim()
	return {
		tick = 0,
		cooldown = 0,
		heat = canonical_heat(),
		canonical = canonical_heat(),
	}
end

local function add_source(grid, x, y, strength, radius_x, radius_y)
	for yy = math.max(1, y - radius_y), math.min(#grid, y + radius_y) do
		for xx = math.max(1, x - radius_x), math.min(#grid[yy], x + radius_x) do
			local dx = math.abs(xx - x) / math.max(1, radius_x)
			local dy = math.abs(yy - y) / math.max(1, radius_y)
			local falloff = math.max(0, 1 - (dx * 0.72 + dy * 0.95))
			grid[yy][xx] = math.min(1, grid[yy][xx] + strength * falloff)
		end
	end
end

local function overlay_ember(rows, tick)
	local ember
	if tick >= 4 and tick <= 6 then
		ember = { y = SIM_TOP_PAD + 4, x = 15, ch = "Y" }
	elseif tick <= 9 then
		ember = { y = SIM_TOP_PAD + 3, x = 15, ch = "o" }
	elseif tick <= 12 then
		ember = { y = SIM_TOP_PAD + 3, x = 16, ch = "O" }
	elseif tick <= 15 then
		ember = { y = SIM_TOP_PAD + 2, x = 17, ch = "R" }
	elseif tick <= 17 then
		ember = { y = SIM_TOP_PAD + 1, x = 18, ch = "R" }
	end
	if not ember then
		return
	end
	local row = rows[ember.y]
	if not row then
		return
	end
	rows[ember.y] = row:sub(1, ember.x - 1) .. ember.ch .. row:sub(ember.x + 1)
end

local function heat_to_pixels(sim, envelope, show_ember)
	local rows = {}
	for y = 1, fire_height() do
		local row = canonical_row(y)
		local canonical_y = y - SIM_TOP_PAD
		local out = {}
		for x = 1, #row do
			local v = sim.heat[y][x] or 0
			local canonical = row:sub(x, x)
			if canonical_y >= 5 and canonical ~= "." then
				v = math.max(v, heat_for(canonical) * (0.9 + 0.08 * envelope))
			end
			if canonical_y >= 5 and canonical == "." then
				local left = heat_for(row:sub(math.max(1, x - 1), math.max(1, x - 1)))
				local right = heat_for(row:sub(math.min(#row, x + 1), math.min(#row, x + 1)))
				if left == 0 and right == 0 then
					v = math.min(v, 0.16)
				end
			end
			out[x] = char_for_heat(v)
		end
		rows[y] = table.concat(out)
	end
	if show_ember then
		overlay_ember(rows, sim.tick)
	end
	return rows
end

local function step_sim(sim, envelope)
	sim.tick = sim.tick + 1
	local width, height = fire_width(), fire_height()
	local grow = 0.55 + 0.45 * envelope
	local wind = math.sin(sim.tick * 0.62) * 0.55 + (math.random() - 0.5) * 0.42
	local prev = sim.heat
	local next_heat = {}

	for y = 1, height do
		next_heat[y] = {}
		for x = 1, width do
			local drift = wind > 0 and -1 or 1
			local below = prev[math.min(height, y + 1)][x] or 0
			local below_drift = prev[math.min(height, y + 1)][math.max(1, math.min(width, x + drift))] or 0
			local two_below = prev[math.min(height, y + 2)][x] or 0
			local base = heat_for(canonical_row(y):sub(x, x)) * (0.5 + 0.35 * grow)
			local noise = (math.random() - 0.42) * 0.09 * grow
			next_heat[y][x] = math.max(
				0,
				math.min(1, base + below * 0.48 + below_drift * 0.24 + two_below * 0.14 + noise - y * 0.012)
			)
		end
	end

	add_source(next_heat, 8, SIM_TOP_PAD + 6, 0.44 * grow, 4, 2)
	add_source(next_heat, 8, SIM_TOP_PAD + 5, 0.27 * grow, 3, 3)
	add_source(next_heat, 15, SIM_TOP_PAD + 6, 0.28 * grow, 3, 1)
	add_source(next_heat, 15, SIM_TOP_PAD + 5, 0.2 * grow, 2, 2)
	if sim.tick >= 5 and sim.tick <= 13 then
		add_source(next_heat, 7 + math.floor((sim.tick - 5) / 3), SIM_TOP_PAD + 2, 0.2 * envelope, 2, 1)
	end

	sim.heat = next_heat
	return heat_to_pixels(sim, envelope, true)
end

local function step_cooldown(sim)
	sim.cooldown = sim.cooldown + 1
	if sim.cooldown >= SIM_COOLDOWN_TICKS then
		sim.heat = sim.canonical
		return heat_to_pixels(sim, 0, false), true
	end
	local width, height = fire_width(), fire_height()
	local blend = 0.28 + 0.16 * (sim.cooldown / SIM_COOLDOWN_TICKS)
	local next_heat = {}
	for y = 1, height do
		next_heat[y] = {}
		for x = 1, width do
			local current = sim.heat[y][x] or 0
			local target = sim.canonical[y][x] or 0
			next_heat[y][x] = current * (1 - blend) + target * blend
		end
	end
	sim.heat = next_heat
	return heat_to_pixels(sim, 0, false), false
end

local function cold_sim()
	local heat = {}
	for y = 1, fire_height() do
		heat[y] = {}
		for x = 1, fire_width() do
			heat[y][x] = 0
		end
	end
	return { tick = 0, cooldown = 0, ignite = 0, heat = heat, canonical = canonical_heat() }
end

local function smoothstep(t)
	t = math.max(0, math.min(1, t))
	return t * t * (3 - 2 * t)
end

-- One tick of the ignition: a spark at the center of the base catches and
-- spreads outward along it while heat rises from the base with random drift
-- and loss, so ragged flames lick upward. The shown heat is blended from the
-- sim toward the logo's fire by a weight that rises smoothly, so the noise dies
-- away as the flame calms and the last frame is the logo itself. Frames also
-- slow down as it settles, and the ignition ends as soon as the picture stops
-- changing much. Returns the pixel rows and whether this was the last frame.
local function fire_rows(sim, settle)
	local rows = {}
	for y = 1, fire_height() do
		local out = {}
		for x = 1, fire_width() do
			out[x] = char_for_heat(sim.heat[y][x] * (1 - settle) + sim.canonical[y][x] * settle)
		end
		rows[y] = table.concat(out)
	end
	return rows
end

local function rows_diff(a, b)
	local n = 0
	for y = 1, #a do
		for x = 1, #a[y] do
			if a[y]:byte(x) ~= b[y]:byte(x) then
				n = n + 1
			end
		end
	end
	return n
end

local function step_ignite(sim)
	sim.ignite = sim.ignite + 1
	local width, height = fire_width(), fire_height()
	local base = SIM_TOP_PAD + #banner.FIRE_PIXELS - 1
	local center = (width + 1) / 2
	local reach = sim.ignite * width * IGNITE_SPREAD_PER_TICK
	local prev = sim.heat
	local heat = {}
	for y = 1, height do
		heat[y] = {}
		for x = 1, width do
			local v = 0
			if y < base then
				local src = math.max(1, math.min(width, x + math.random(-1, 1)))
				v = math.max(0, prev[y + 1][src] - (0.04 + 0.2 * math.random()))
			elseif y == base then
				local ramp = math.min(1, math.max(0, (reach - math.abs(x - center)) / 3))
				v = math.min(1, sim.canonical[y][x] * ramp * (0.85 + 0.3 * math.random()))
			end
			heat[y][x] = v
		end
	end
	sim.heat = heat
	local settle = smoothstep((sim.ignite - IGNITE_FREE_TICKS) / (IGNITE_TICKS - IGNITE_FREE_TICKS))
	sim.delay_ms = math.floor(IGNITE_START_DELAY_MS + (IGNITE_END_DELAY_MS - IGNITE_START_DELAY_MS) * settle + 0.5)
	local rows = fire_rows(sim, settle)
	local done = sim.ignite >= IGNITE_TICKS
		or (settle >= IGNITE_SETTLED and sim.shown ~= nil and rows_diff(rows, sim.shown) <= IGNITE_SETTLED_DIFF)
	sim.shown = rows
	if done and settle < 1 then
		rows = fire_rows(sim, 1)
	end
	return rows, done
end

-- Show `pixels` as the fire, or the logo's own fire for `nil`. Paints only
-- repaint on request, so every frame of the animation asks for one.
local function show_fire(pixels)
	state.fire_pixels = pixels
	if state.paint then
		state.paint:invalidate()
	end
end

local function cancel_animation()
	if state.timer then
		state.timer:remove()
	end
	state.timer = nil
	state.sim = nil
	show_fire(nil)
end

local function teardown()
	cancel_animation()
	state.held = false
	if state.decoration then
		state.decoration:close()
	end
	if state.paint then
		state.paint:remove()
	end
	state.decoration = nil
	state.paint = nil
	state.version_buf = nil
	state.version_win = nil
end

local function paint_rows_for_frame()
	local fire = state.fire_pixels or banner.FIRE_PIXELS
	return banner.logo_mark_pixels(fire)
end

local function paint_logo(slice)
	local w = banner.logo_mark_size()
	local col0 = math.max(0, math.floor((slice:width() - w) / 2))
	local row0 = state.fire_pixels and 0 or FIRE_HEADROOM
	banner.paint_pixels(slice, col0, row0, paint_rows_for_frame())
end

-- One tick of the animation loop. While `held`, advances the sim with
-- envelope ramping toward sustain. After release, blends heat toward
-- canonical until the fire snaps back, then drops the sim.
local function tick_animation()
	state.timer = nil
	if not state.decoration or not state.sim then
		return
	end
	if state.held then
		local envelope = math.min(1, state.sim.tick / SIM_RAMP_TICKS)
		show_fire(step_sim(state.sim, envelope))
	elseif state.sim.ignite then
		local pixels, done = step_ignite(state.sim)
		show_fire(pixels)
		if done then
			state.sim = nil
			return
		end
	else
		local pixels, done = step_cooldown(state.sim)
		show_fire(not done and pixels or nil)
		if done then
			state.sim = nil
			return
		end
	end
	state.timer = smelt.timer.after(state.sim.delay_ms or SIM_DELAY_MS, tick_animation)
end

local function on_press()
	if state.timer then
		state.timer:remove()
		state.timer = nil
	end
	state.held = true
	if state.sim then
		state.sim.cooldown = 0
		state.sim.ignite = nil
		state.sim.delay_ms = nil
	else
		state.sim = seeded_sim()
	end
	local envelope = math.min(1, math.max(1, state.sim.tick + 1) / SIM_RAMP_TICKS)
	show_fire(step_sim(state.sim, envelope))
	state.timer = smelt.timer.after(SIM_DELAY_MS, tick_animation)
end

local function on_release()
	state.held = false
end

-- Open with the fire already catching: the first frame is the spark, so the
-- animation starts the moment the splash appears. A press while it burns takes
-- over like any other press.
local function start_ignite()
	state.held = false
	state.sim = cold_sim()
	show_fire((step_ignite(state.sim)))
	state.timer = smelt.timer.after(state.sim.delay_ms, tick_animation)
end

-- Build the buffer that sits under the logo. Holds the version line plus
-- any lines contributed via `smelt.banner.subtitle(fn)`.
local function ensure_label_window(lines, width)
	local buf = smelt.buf.new({ name = "smelt.banner.label.buf" })
	local rendered = {}
	local pads = {}
	for i, entry in ipairs(lines) do
		local text = smelt.text.fit(banner.entry_text(entry), width, { pad = false })
		pads[i] = math.max(0, math.floor((width - smelt.text.width(text)) / 2))
		rendered[i] = string.rep(" ", pads[i]) .. text
	end
	buf:set_lines(rendered)
	local ns = smelt.ns("smelt.banner.label")
	buf:clear_ns(ns)
	for i, entry in ipairs(lines) do
		if entry.spans then
			local col = pads[i]
			for _, span in ipairs(entry.spans) do
				local stop = math.min(col + #span.text, #rendered[i])
				if span.style and stop > col then
					buf:mark(ns, i, col, { end_col = stop, style = span.style })
				end
				col = stop
			end
		elseif entry.style then
			buf:mark(ns, i, 0, { end_col = #rendered[i], style = entry.style })
		end
	end
	local win = smelt.win.new(buf, {
		name = "smelt.banner.label.win",
		surface = "selectable_text",
		scrollbar = false,
	})
	state.version_buf = buf
	state.version_win = win
	return win
end

local function transcript_rect()
	local transcript = smelt.transcript.win
	return transcript and transcript:rect() or nil
end

local function open_splash()
	if state.decoration then
		return
	end
	-- A relayout keeps the paint, so a running animation carries on. Closing
	-- the decoration drops the paint's event handlers, so each opening adds them.
	if not state.paint then
		state.fire_pixels = nil
		state.paint = smelt.paint.new(paint_logo, { name = "smelt.banner.splash.paint" })
	end
	state.paint:on("press", on_press)
	state.paint:on("release", on_release)
	local logo_w, logo_h = banner.logo_mark_size()
	local subtitles, version_suffix = banner.collect_subtitles()
	local label_lines = { banner.version_entry(smelt.build.display or "", version_suffix) }
	for _, sub in ipairs(subtitles) do
		label_lines[#label_lines + 1] = sub
	end
	local max_label_w = 0
	for _, entry in ipairs(label_lines) do
		max_label_w = math.max(max_label_w, smelt.text.width(banner.entry_text(entry)))
	end
	local rect = transcript_rect()
	local w = math.min(math.max(logo_w, max_label_w) + 2, rect.width)
	-- Reserve FIRE_HEADROOM cells above the wordmark inside the paint
	-- leaf so the fire animation grows upward without painting outside the
	-- overlay rect (which would bleed under higher-z modals like /help).
	local paint_h = logo_h + FIRE_HEADROOM
	local label_h = #label_lines
	local label_win = ensure_label_window(label_lines, w)
	-- Paint slot on top, label buffer below. `size` pins each slot's
	-- natural width to `w` so the overlay centers exactly.
	local sized = smelt.ui.vbox({
		{
			smelt.ui.leaf(state.paint, {
				size = { w, paint_h },
			}),
			height = paint_h,
		},
		{
			smelt.ui.leaf(label_win, { size = { w, label_h } }),
			height = label_h,
		},
	})
	state.decoration = smelt.transcript.win:decorate({
		align = "center",
		z = 0,
		transparent = true,
		layout = sized,
	})
end

-- The splash is sized to the logo + version + plugin subtitles. Suppress it
-- when the current transcript is too short; owner-scoped decorations follow
-- transcript geometry automatically when prompt chrome changes.
local function transcript_fits_banner()
	local rect = transcript_rect()
	if not rect or not rect.height then
		return false
	end
	local _, logo_h = banner.logo_mark_size()
	local label_h = 1 -- version line, always present
	label_h = label_h + #banner.collect_subtitles()
	-- `FIRE_HEADROOM` reserves rows above the wordmark for the fire
	-- animation; without it the centered overlay clips on its first paint.
	return rect.height >= logo_h + FIRE_HEADROOM + label_h
end

local function turn_active()
	local work_state = smelt.signal.get("work_state")
	return work_state == "working" or work_state == "retrying" or work_state == "paused"
end

-- Show the splash when the session is idle and empty, hide it otherwise.
-- `rebuild == true` reopens an open splash with the current subtitle lines;
-- event handlers pass their context table instead and keep it as is.
local function refresh(rebuild)
	if turn_active() or not smelt.transcript.is_empty() or not transcript_fits_banner() then
		teardown()
		return
	end
	if rebuild == true and state.decoration then
		state.decoration:close()
		state.decoration = nil
	end
	open_splash()
end

banner.on_subtitles_changed(function()
	refresh(true)
end)

-- session_started covers /reset, /fork, /resume; input_submit covers
-- shell escapes (`!cmd`) and any input the user submits; work_state
-- covers every turn, from when it shows until it ends or is taken back;
-- history covers rewind / compaction / load. ready ensures the host
-- pointer is live before the first paint.
smelt.events.on("session_started", refresh)
smelt.events.on("input_submit", teardown)
smelt.signal.on("work_state", refresh)
smelt.events.on("history", refresh)
smelt.events.on("ready", function(ctx)
	-- The decoration is transcript-owned, so any transcript resize can make it fit
	-- or stop fitting without needing screen-position bookkeeping.
	local t = smelt.transcript.win
	if t and t.on then
		t:on("resized", function() refresh(true) end)
	end
	refresh()
	if ctx.kind == "launch" and state.decoration then
		start_ignite()
	end
end)

smelt.events.on("unload", function(ctx)
	local resume = smelt.session.resume_argv()
	-- A restarted UI shows the session again, and one that detached said how.
	local shown = ctx.reason == "restart" or ctx.reason == "detach"
	if ctx.kind ~= "exit" or not resume or shown then
		return
	end
	local rows = banner.LOGO_MARK_PIXELS
	local version_text = smelt.build.display or ""
	local pad = math.max(0, math.floor((#rows[1] - #version_text) / 2))
	print(banner.ansi_render(rows))
	print(string.rep(" ", pad) .. "\27[2m" .. version_text .. "\27[0m")
	print("")
	io.write(string.format("\27[2mresume with:\n%s\27[0m\n\n", smelt.shell.join(resume)))
end)
