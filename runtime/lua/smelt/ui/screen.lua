local ui, internal = smelt.ui, __smelt_internal.ui
local compose = ui.composer("screen", {
  root = { "top", "headerline", "body", "statusline", "bottom" },
  body = { "left", "center", "right" },
  center = { "before_transcript", "transcript", "after_transcript", "before_prompt", "prompt", "after_prompt", "dialog" },
})

local function destination(name)
  ui.declare(name, { destination = true })
  return ui.slot(name)
end
local top, bottom = destination("screen.top"), destination("screen.bottom")
local left, right = destination("screen.left"), destination("screen.right")
local above, below = destination("transcript.before"), destination("transcript.after")
local before, after = destination("prompt.before"), destination("prompt.after")

local function center_parts(state)
  if state.dialog then
    -- Leave context above the drawer, but give an approval room on short screens.
    local reserve = 5
    local decision = state.dialog_blocks_agent and 10 or 1
    local cap = math.max(decision, state.term_h - reserve)
    local height = __smelt_internal.dialog.height(state.term_w, state.term_h, cap)
    if state.dialog_expanded then height = math.max(1, cap) end
    return { dialog = state.dialog, transcript = ui.leaf(smelt.transcript.win) }, { dialog = height }
  end
  local prompt, rows = smelt.prompt.node({ input_rows = state.prompt_input_rows, max_rows = state.term_h - 2 })
  return {
    before_transcript = above, transcript = ui.leaf(smelt.transcript.win), after_transcript = below,
    before_prompt = before, prompt = prompt, after_prompt = after,
  }, { prompt = rows }
end

local function center(ctx)
  local p = ctx.parts
  if p.dialog then
    return ui.vbox({
      { p.transcript, height = "fill" },
      { p.dialog, height = ctx.rows.dialog },
    })
  end
  return ui.vbox({
    { p.before_transcript, height = "fit" },
    { p.transcript, height = "min:2" },
    { p.after_transcript, height = "fit" },
    { p.before_prompt, height = "fit" },
    { p.prompt, height = ctx.rows.prompt },
    { p.after_prompt, height = "fit" },
  })
end

local function body_parts(state)
  return { left = left, center = compose("center", { data = state, parts = center_parts }), right = right }
end

-- Construct once, after init.lua has configured split preferences. Empty
-- slots collapse with their dividers; the handles survive both cases.
local west, east
local function body(ctx)
  local p = ctx.parts
  local content = p.center
  if ctx.data.term_w < 60 then return content end
  if internal.has_sources("screen.right") then
    east = east or ui.split("horizontal", {
      key = "screen.right", pane = "second", size = 22, resize = "cells", min_first = 30, min_second = 10,
    })
    content = east:layout(content, p.right)
  end
  if internal.has_sources("screen.left") then
    west = west or ui.split("horizontal", {
      key = "screen.left", size = 22, resize = "cells", min_first = 10, min_second = 40,
    })
    content = west:layout(p.left, content)
  end
  return content
end

local function root_parts(state)
  local header, header_rows = smelt.headerline:node(), smelt.headerline:rows()
  local status, status_rows = smelt.statusline:node(), smelt.statusline:rows()
  local inner = setmetatable({ term_h = math.max(0, state.term_h - header_rows - status_rows) }, { __index = state })
  return {
    top = top, headerline = header, statusline = status, bottom = bottom,
    body = ui.region("workspace", compose("body", { data = inner, parts = body_parts })),
  }, { headerline = header_rows, statusline = status_rows }
end

local function root(ctx)
  local p = ctx.parts
  -- Reserve the bars before the body claims its minimum on short terminals.
  return ui.vbox({
    { p.top, height = "fit" },
    { p.headerline, height = ctx.rows.headerline },
    { p.body, height = "min:6" },
    { p.statusline, height = ctx.rows.statusline },
    { p.bottom, height = "fit" },
  })
end

-- A rejected composer must not hide a decision or its key hints. Use only
-- retained leaves here, without mounting slots from the failed screen.
function internal.fallback_screen(state)
  local status, rows = smelt.statusline:node(), smelt.statusline:rows()
  local body = state.dialog or ui.vbox({
    { ui.leaf(smelt.transcript.win), height = "fill" },
    { ui.leaf(smelt.prompt.win), height = state.prompt_input_rows },
  })
  return ui.vbox({
    { body, height = "min:1" },
    { status, height = math.min(rows, math.max(0, state.term_h - 1)) },
  })
end

function internal.compose_screen(state)
  return internal.mount_screen(compose("root", { data = state, parts = root_parts }))
end

ui.source("screen", "root", root)
ui.source("screen", "body", body)
ui.source("screen", "center", center)
