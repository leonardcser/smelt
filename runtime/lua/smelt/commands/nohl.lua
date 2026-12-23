-- Clear active search highlights.

local function clear_search()
  smelt.vim.clear_search()
end

smelt.cmd.register("nohl", clear_search, { description = "clear search highlights" })
smelt.cmd.register("nohlsearch", clear_search, { description = "clear search highlights", hidden = true })
smelt.cmd.register("noh", clear_search, { description = "clear search highlights", hidden = true })
