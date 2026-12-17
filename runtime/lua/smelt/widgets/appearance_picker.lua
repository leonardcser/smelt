-- The picker reports its initial row on open. Capture the session then,
-- and only preview subsequent selections from navigation or filtering.
return function(name, opts)
  local before
  local preview = opts.on_select
  opts.prepare = function() before = nil end
  opts.on_select = function(item)
    if not before then
      before = smelt.theme.session()
      return
    end
    preview(item)
  end
  opts.on_dismiss = function()
    if before then smelt.theme.set_session(before) end
  end
  return smelt.cmd.register_picker(name, opts)
end
