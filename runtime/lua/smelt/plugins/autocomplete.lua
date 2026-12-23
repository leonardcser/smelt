-- Local completion from prompt history, the current draft and recent replies.
-- Opt in with `require("smelt.plugins.autocomplete")`.

local factory = require("smelt.completers.sources")
local M = {
  history = factory.history, references = factory.references,
  words = factory.words, phrases = factory.phrases, model = factory.model,
  predict = factory.predict,
}

local set_sources = __smelt_internal.prompt.inline_group()

---@class smelt.plugins.autocomplete.Opts
---@field sources? table[] Sources to ask, in order. Defaults to references, then history.

function M.setup(opts)
  opts = __smelt_internal.options("smelt.plugins.autocomplete.Opts", opts)
  set_sources(opts.sources or { M.references(), M.history() })
  return M
end

return M.setup()
