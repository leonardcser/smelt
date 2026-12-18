-- Esc returns to the prompt, unqueues messages or jumps to the latest output; Esc Esc cancels or rewinds.

local bottom_pill = smelt.transcript.pills.bottom

-- Whether Esc jumps to the latest output. A draft keeps the reading position.
local function can_jump()
  local view = smelt.transcript.view()
  if not view or not view.viewport.scrollable then return false end
  if view.viewport.following_tail or view.viewport.at_bottom then return false end
  return smelt.prompt.win:focused()
    and not smelt.prompt.is_modal()
    and smelt.prompt.is_empty()
    and #smelt.prompt.queued() == 0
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
  -- Consume the key: the next Esc must not cancel the turn.
  if smelt.prompt.unqueue() then return true end
  if can_jump() then smelt.transcript.follow_tail() end
  return false
end, { desc = "leave transcript / unqueue / jump to latest" })

smelt.keymap.set("", "<Esc><Esc>", function(ctx)
  local restore_insert = ctx.vim_mode_at_chord_start == "insert"

  if smelt.prompt.unqueue() then
    if restore_insert then
      smelt.vim.set_mode("insert")
    end
    return
  end

  local engine = smelt.engine.state()
  local paused = engine.paused and engine.continuation_token ~= nil
    and engine.error_kind ~= "cancelled"
  if paused or engine.turn_active or smelt.work.is_busy() then
    if smelt.session.rewind_active_turn_if_clean({ restore_vim_insert = restore_insert }) then
      return
    end
    smelt.engine.cancel()
    if restore_insert then
      smelt.vim.set_mode("insert")
    end
    return
  end

  if restore_insert then
    smelt.cmd.run("rewind insert quiet")
  else
    smelt.cmd.run("rewind quiet")
  end
end, { desc = "unqueue / cancel work / rewind" })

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
  return hinted and { text = " esc ", style = hint_style() } or nil
end)

-- Show the hint only while the next Esc jumps. During a chord it would cancel
-- or rewind instead.
local function sync_hint()
  local mode = smelt.vim.mode()
  local jumps = (mode == nil or mode == "normal")
    and smelt.signal.get("keymap_pending") == ""
    and not smelt.signal.get("notification_visible")
    and can_jump()
  if jumps == hinted then return end
  hinted = jumps
  bottom_pill:invalidate()
end

smelt.transcript.watch_view(sync_hint)
for _, event in ipairs({ "text_changed", "focus", "blur" }) do
  smelt.prompt.win:on(event, sync_hint)
end
for _, signal in ipairs({ "vim_mode", "keymap_pending", "prompt_queue_revision", "notification_visible" }) do
  smelt.signal.on(signal, sync_hint)
end
