-- Restore a stashed draft after sending or queueing a message.

return smelt.events.on("prompt_submit", function()
  if smelt.prompt.is_available() and smelt.prompt.is_empty() then
    smelt.prompt.unstash()
  end
end)
