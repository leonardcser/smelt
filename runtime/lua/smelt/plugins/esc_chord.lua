-- Esc returns to the prompt, or unqueues messages at the latest output; Esc Esc jumps to the latest output, then cancels or rewinds.

local bottom_pill = smelt.transcript.pills.bottom

local function scrolled_up()
  local view = smelt.transcript.view()
  if not view or not view.viewport.scrollable then return false end
  return not (view.viewport.following_tail or view.viewport.at_bottom)
end

-- Notices and suggestions bind Esc in the prompt and transcript scopes, so
-- they come before this global binding. Returning false lets a second Esc
-- complete the chord.
smelt.keymap.set("", "<Esc>", function()
  if smelt.transcript.win:focused() then
    -- With Vim, Esc belongs to the transcript's Normal mode.
    if smelt.vim.mode() == nil then smelt.prompt.win:focus() end
    return false
  end
  if not smelt.prompt.win:focused() then return false end
  -- Esc Esc jumps to the latest output before anything touches the queue.
  if scrolled_up() then return false end
  -- Consume the key: the next Esc must not cancel the turn.
  return smelt.prompt.unqueue()
end, { description = "leave transcript / unqueue" })

smelt.keymap.set("", "<Esc><Esc>", function(ctx)
  local restore_insert = ctx.vim_mode_at_chord_start == "insert"
  local function done()
    if restore_insert then smelt.vim.set_mode("insert") end
  end

  -- Reading older output: come back to the latest before changing anything.
  if scrolled_up() then
    smelt.transcript.follow_tail()
    return done()
  end

  if smelt.prompt.unqueue() then return done() end

  local engine = smelt.engine.state()
  local paused = engine.paused and engine.continuation_token ~= nil
    and engine.error_kind ~= "cancelled"
  if paused or engine.turn_active or smelt.work.is_busy() then
    if smelt.session.rewind_active_turn_if_clean({ restore_vim_insert = restore_insert }) then
      return
    end
    smelt.engine.cancel()
    return done()
  end

  if restore_insert then
    smelt.cmd.run("rewind", { "insert", "quiet" })
  else
    smelt.cmd.run("rewind", { "quiet" })
  end
end, { description = "jump to latest / unqueue / cancel work / rewind" })

-- ── pill hint ───────────────────────────────────────────────────────

local hinted = false

local function hint_style()
  local style = bottom_pill:config().style
  local dimmed = { dim = true }
  if type(style) == "string" then
    dimmed.hl_group = style
  else
    for key, value in pairs(style or {}) do dimmed[key] = value end
    dimmed.dim = true
  end
  return dimmed
end

bottom_pill:add_builtin("escape", function()
  return hinted and { text = " esc esc ", style = hint_style() } or nil
end)

-- Show the hint only while Esc Esc jumps. A notice goes first.
local function sync_hint()
  local jumps = scrolled_up()
    and not smelt.signal.get("notification_visible")
  if jumps == hinted then return end
  hinted = jumps
  bottom_pill:invalidate()
end

smelt.transcript.watch_view(sync_hint)
smelt.signal.on("notification_visible", sync_hint)
