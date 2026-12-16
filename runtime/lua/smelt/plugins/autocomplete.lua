-- Local completion from prompt history, the current draft and recent replies.
-- Opt in with `require("smelt.plugins.autocomplete")`.

local factory = require("smelt.completers.sources")
local M = {
  history = factory.history, references = factory.references,
  words = factory.words, phrases = factory.phrases, model = factory.model,
  predict = factory.predict,
}

local set_sources = __smelt_internal.prompt.inline_group()

function M.setup(opts)
  opts = opts or {}
  for key in pairs(opts) do
    assert(key == "sources", "autocomplete: unknown option " .. tostring(key))
  end
  set_sources(opts.sources or { M.references(), M.history() })
  return M
end

return M.setup()
