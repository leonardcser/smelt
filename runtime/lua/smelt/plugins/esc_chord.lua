-- Esc returns to the prompt or unqueues messages; Esc Esc cancels or rewinds.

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
  return false
end, { desc = "leave transcript / unqueue" })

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
