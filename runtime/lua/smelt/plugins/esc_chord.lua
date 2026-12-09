-- Esc-Esc: restore queued input first, otherwise cancel in-flight work
-- or rewind to the previous turn when idle.

smelt.keymap.set("", "<Esc><Esc>", function(ctx)
  local restore_insert = ctx.vim_mode_at_chord_start == "insert"

  if __smelt_internal.prompt._unqueue() then
    if restore_insert then
      smelt.vim.set_mode("insert")
    end
    return
  end

  local engine = smelt.engine.state()
  local paused = engine.paused and engine.continuation_token ~= nil
    and engine.error_kind ~= "cancelled"
  if paused or engine.turn_active or smelt.work.is_busy() then
    if __smelt_internal.session._rewind_active_turn_if_clean({ restore_vim_insert = restore_insert }) then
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
