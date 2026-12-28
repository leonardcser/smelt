-- Optional show_progress tool: live progress bars in the transcript for a background command, which keep moving while the agent is idle.

local transcript_defaults = require("smelt.transcript.defaults")
local layout = smelt.layout

-- An estimate from less than this says little.
local MIN_ESTIMATE_MS = 2000
local MIN_BAR_COLS, MAX_BAR_COLS = 8, 40
-- Several bars are shorter, to leave room for their names and messages.
local MAX_ROW_BAR_COLS = 24
local MAX_NAME_COLS = 24
local MIN_MESSAGE_COLS = 8
local MAX_ROWS = 12
-- Room beside a single bar for the percentage, the count and the time left.
local STATS_COLS = 34

---------------------------------------------------------------------------
-- Progress lines
---------------------------------------------------------------------------

local PERCENT = "()%f[%w.](%d+%.?%d*)%s*%%()"
local COUNT = "()%f[%w./](%d+%.?%d*)%s*/%s*(%d+%.?%d*)%f[^%w./]()"

-- Read `42% message` or `42/100 message`. Text may also come first, as in
-- `[42/100] message`. Returns nil for a line without progress, else the
-- progress and where it starts.
local function parse_progress(line)
  local from, percent, to = line:match(PERCENT)
  local fraction, count = percent and tonumber(percent) / 100, nil
  local count_from, done, total, count_to = line:match(COUNT)
  if count_from and (not from or count_from < from) and tonumber(total) > 0 then
    from, to = count_from, count_to
    fraction, count = tonumber(done) / tonumber(total), done .. "/" .. total
  end
  if not fraction or fraction > 1 then return nil end
  local message = line:sub(to):gsub("^[%s%]%):,|-]+", "")
  if message == "" then message = line:sub(1, from - 1):gsub("[%s%[%(:,|-]+$", "") end
  return { fraction = fraction, count = count, message = message ~= "" and message or nil }, from
end

-- The same with the name of the bar in front, as in `name: 42/100 message`.
local function parse_line(line)
  local name, rest = line:match("^%s*(%S.-)%s*:%s*%[?%s*(%d.*)$")
  if name then
    local progress, from = parse_progress(rest)
    if progress and from == 1 then
      progress.name = name
      return progress
    end
  end
  return (parse_progress(line))
end

-- Set `bar` to its latest `progress`. When it ends follows from its average pace
-- so far.
local function advance(bar, progress, now)
  if progress.fraction ~= bar.fraction then
    -- Work that starts over, such as in a next phase, gets a new estimate.
    if not bar.fraction or progress.fraction < bar.fraction then
      bar.since_ms, bar.since_fraction = now, progress.fraction
    end
    local spent, gained = now - bar.since_ms, progress.fraction - bar.since_fraction
    bar.ends_at_ms = spent >= MIN_ESTIMATE_MS and math.floor(now + spent * (1 - progress.fraction) / gained) or nil
  end
  bar.fraction, bar.count, bar.message = progress.fraction, progress.count, progress.message
end

-- Set `bars` to the latest progress in `lines`, adding those that are new. A
-- tool that redraws one line separates its states with carriage returns.
local function read_lines(bars, lines, now)
  local latest = {}
  for _, line in ipairs(lines) do
    for state in line:gsub("\27%[[%d;?]*%a", ""):gmatch("[^\r]+") do
      local progress = parse_line(state)
      local name = progress and (progress.name or "")
      if name and not latest[name] then latest[#latest + 1] = name end
      if name then latest[name] = progress end
    end
  end
  if #latest == 0 then return false end
  local known, changed = {}, false
  for _, bar in ipairs(bars) do known[bar.name or ""] = bar end
  for _, name in ipairs(latest) do
    local bar = known[name]
    if not bar then
      bar = { name = latest[name].name }
      bars[#bars + 1] = bar
    end
    local next_bar = latest[name]
    if bar.fraction ~= next_bar.fraction or bar.count ~= next_bar.count or bar.message ~= next_bar.message then
      advance(bar, next_bar, now)
      changed = true
    end
  end
  return changed
end

---------------------------------------------------------------------------
-- Session: run the command and follow its output
---------------------------------------------------------------------------

if smelt.frontend.runs_session() then
  local bash = assert(smelt.tools.get("bash"), "smelt.plugins.progress needs the bash tool")
  -- What runs, by invocation ID, to go on after a reload: `{ job, bars }`.
  local running = smelt.state.get("progress")

  local function follow(id)
    local call = running[id]
    local following = smelt.process.follow(call.job, {
      on_lines = function(lines)
        if read_lines(call.bars, lines, smelt.time.now_ms()) then
          smelt.tools.set_display_state(id, { bars = call.bars })
        end
      end,
      on_exit = function() running[id] = nil end,
    })
    if not following then running[id] = nil end
  end

  smelt.events.on("ready", function()
    for id in pairs(running) do follow(id) end
  end)

  smelt.tools.register({
    name = "show_progress",
    description = "Show the user live progress bars that keep moving in the background, also after your turn ends. "
      .. "`command` is the long work itself, or a script that polls work that already runs elsewhere. "
      .. "Whenever progress changes it must print and flush one line, `42/100 message` or `42% message`, and it must exit when the work ends. "
      .. "To show several bars at once, start each line with the name of its bar, `name: 42/100 message`. "
      .. "Send other output to a file. Use it when you can measure the progress. "
      .. "Returns a job ID at once and reports when the command exits, so do not poll. Stop it with stop_process.",
    access = bash.access,
    paths = function() return {} end,
    headless = false,
    parameters = {
      type = "object",
      required = { "title", "command" },
      properties = {
        title = { type = "string", description = "What makes progress, max 10 words" },
        command = { type = "string", description = "Bash command that prints the progress lines" },
        access = bash.parameters.properties.access,
      },
    },
    summary = function(args) return args.title or "" end,
    preview = function(args) return layout.code(args.command or "", { lang = "bash" }) end,
    execute = function(args, ctx)
      local result = bash.execute({ command = args.command, description = args.title, run_mode = "background" }, ctx)
      local job = not result.is_error and result.metadata and result.metadata.background_id
      if job then
        running[ctx.invocation_id] = { job = job, bars = {} }
        follow(ctx.invocation_id)
      end
      return result
    end,
  })
end

---------------------------------------------------------------------------
-- UI: draw the bars
---------------------------------------------------------------------------

local DIM = { dim = true }

local function clamp(v, lo, hi) return math.max(lo, math.min(hi, v)) end

local function bar_spans(bar, cols)
  local spans = smelt.ui.progress(bar.fraction, { width = cols, boxed = false, empty_style = DIM })
  spans[#spans + 1] = { text = string.format("  %3d%%", math.floor(bar.fraction * 100)) }
  return spans
end

local function time_left(bar, state, now)
  local left = state == "running" and bar.ends_at_ms and bar.ends_at_ms - now or 0
  return left > 0 and smelt.text.format_duration(left) .. " left" or ""
end

-- One bar without a name, with its message below.
local function single(bar, state, now, width, details)
  local spans = bar_spans(bar, clamp(width - STATS_COLS, MIN_BAR_COLS, MAX_BAR_COLS))
  for _, text in ipairs({ bar.count or "", time_left(bar, state, now) }) do
    if text ~= "" then spans[#spans + 1] = { text = "  " .. text, style = DIM } end
  end
  local rows = { layout.runs({ spans }) }
  if details and bar.message then rows[2] = layout.text(bar.message, { style = "Comment" }) end
  return rows
end

-- The bars that get a row. Finished ones make room for the others first.
local function pick(bars)
  local extra, picked, hidden = #bars - MAX_ROWS, {}, 0
  for _, bar in ipairs(bars) do
    if hidden < extra and bar.fraction == 1 then
      hidden = hidden + 1
    elseif #picked < MAX_ROWS then
      picked[#picked + 1] = bar
    end
  end
  return picked
end

-- One row per bar, in columns: name, bar, percentage, count, time left and
-- message. A narrow transcript leaves out the last ones.
local function table_rows(bars, state, now, width)
  local picked = pick(bars)
  local names, counts, lefts, has_message = 0, 0, 0, false
  for _, bar in ipairs(picked) do
    names = math.max(names, smelt.text.width(bar.name or ""))
    counts = math.max(counts, smelt.text.width(bar.count or ""))
    lefts = math.max(lefts, smelt.text.width(time_left(bar, state, now)))
    has_message = has_message or bar.message ~= nil
  end
  names = math.min(names, MAX_NAME_COLS, math.max(1, width // 3))
  -- The gap after the name, and the percentage with its gap.
  local room = width - names - 2 - 6
  local function column(cols, enough)
    if cols == 0 or room - cols - 2 < enough then return 0 end
    room = room - cols - 2
    return cols
  end
  counts = column(counts, MIN_BAR_COLS)
  lefts = column(lefts, MIN_BAR_COLS)
  local cols = clamp(room, 1, has_message and MAX_ROW_BAR_COLS or MAX_BAR_COLS)
  local message_cols = room - cols - 2

  local rows = {}
  for i, bar in ipairs(picked) do
    local spans = bar_spans(bar, cols)
    table.insert(spans, 1, { text = smelt.text.fit(bar.name or "", names) .. "  " })
    local function add(text, width_cols, style)
      if width_cols > 0 then spans[#spans + 1] = { text = "  " .. smelt.text.fit(text, width_cols), style = style } end
    end
    add(bar.count or "", counts, DIM)
    add(time_left(bar, state, now), lefts, DIM)
    if bar.message and message_cols >= MIN_MESSAGE_COLS then add(bar.message, message_cols, "Comment") end
    rows[i] = layout.line(spans)
  end
  if #bars > #picked then
    rows[#rows + 1] = layout.text("+" .. #bars - #picked .. " more", { style = "Comment" })
  end
  return rows
end

local function draw(block, ctx, details)
  local state = block.background_state
  if not state then return nil end
  local bars = {}
  for i, bar in ipairs(block.display_state and block.display_state.bars or {}) do
    -- A command that succeeds has done everything, whatever it printed last.
    local finished = state == "completed" and bar.fraction < 1
    bars[i] = finished and { name = bar.name, fraction = 1, message = bar.message } or bar
  end
  if #bars == 0 and state == "completed" then bars[1] = { fraction = 1 } end

  local rows, width = {}, ctx.width - 2
  if #bars == 1 and not bars[1].name then
    rows = single(bars[1], state, ctx.now_ms, width, details)
  elseif #bars > 0 then
    rows = table_rows(bars, state, ctx.now_ms, width)
  elseif state == "running" then
    rows[1] = layout.text("waiting for progress", { style = "Comment" })
  end
  local node = layout.vbox(rows)
  -- The time left counts down between changes.
  return state == "running" and layout.refresh(node, { after_ms = 1000 }) or node
end

smelt.transcript.register_tool("show_progress", {
  default_view = "peek",
  compact = function(block, ctx) return draw(block, ctx, false) end,
  body = function(block, ctx)
    local progress = draw(block, ctx, true)
    if not progress then
      return block.output and transcript_defaults.render_tool_output(block.output, ctx) or nil
    end
    if ctx.view_state ~= "expanded" then return progress end
    return layout.vbox({ progress, layout.code(block.args and block.args.command or "", { lang = "bash" }) })
  end,
})
