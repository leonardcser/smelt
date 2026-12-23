-- `smelt.program.open`: a program that takes the screen until it ends.
local Surface = require("smelt.surface")
local target = smelt.ui.declare("program", { host = "overlay" })
local SCOPE = "program.view"

smelt.keymap.scope(SCOPE, {
  extends = "program", desc = "The output of a program opened over the session",
  actions = { close = "Go back to the program, or close once it ended", stop = "Stop the program" },
  keys = { { "n", "q", "close" }, { "n", "<C-x>", "stop" } },
})

---@class smelt.program.OpenOpts
---@field cwd? string Directory to run in, relative to the session cwd. Defaults to it.
---@field env? table<string, string> Environment variables to add.
---@field title? string Shown above the program. Defaults to the title the program sets, else to the command.
---@field keep? boolean Whether the output stays open once the program ended. By default it does when the program leaves text on the screen, as full-screen programs do not.
---@field on_exit? fun(status: smelt.program.Status) Called when the program ended while its window is open.

local function ending(status)
  if status.error then return status.error end
  if status.signal then return "ended by signal " .. status.signal end
  return "exit " .. status.code
end

local View = {}
View.__index = View

function View:title()
  if self.opts.title then return self.opts.title end
  local title = self.program:title()
  return title ~= "" and title or table.concat(self.argv, " ")
end

function View:context()
  local status = self.program:status()
  if status then return ending(status) end
  return self.program:browsing() and "output so far" or ""
end

function View:hints()
  local function hint(action, label, mode)
    return { scope = SCOPE, action = action, label = label, mode = mode }
  end
  if not self.program:browsing() then return { hint("browse", "browse output", "t") } end
  if self.program:status() then return { { "/", "search" }, hint("close") } end
  return { hint("resume", "back to program"), { "/", "search" }, hint("stop") }
end

function View:back()
  if not self.program:resume() and self.program:status() then self.overlay:close() end
end

function View:ended()
  local status, keep = self.program:status(), self.opts.keep
  if status.error then
    keep = false
    smelt.notify.error(status.error)
  elseif keep == nil then
    keep = self.program:text():find("%S") ~= nil
  end
  if keep then self.surface:invalidate() else self.overlay:close() end
end

--- Run `argv`, such as `{ "nvim", "notes.md" }`, in a terminal over the
--- session, and return its handle. smelt keeps working behind it. The
--- program gets every key; `Ctrl+\ Ctrl+N` browses its output instead.
--- Keymap scope `program.view` holds the keys. A config reload waits until
--- the view closes. See `smelt.program.new` to place the window yourself.
---@tier ui_host
---@type fun(argv: string[], opts?: smelt.program.OpenOpts): smelt.program.Program
function smelt.program.open(argv, opts)
  opts = opts or {}
  local program = smelt.program.new(argv, { cwd = opts.cwd, env = opts.env })
  local self = setmetatable({ program = program, argv = argv, opts = opts }, View)
  self.surface = Surface.new(target, false, {
    title = function() return self:title() end,
    context = function() return self:context() end,
    hints = function() return self:hints() end,
  })
  local win = program:win()
  self.overlay = self.surface:overlay({ layout = smelt.ui.leaf(win) })
  win:scope(SCOPE, {
    close = function() self:back() end,
    stop = function() program:stop() end,
  })
  win:on("dismiss", function() self:back(); return true end)
  program:on("title", function() self.surface:invalidate() end)
  program:on("mode", function() self.surface:invalidate() end)
  program:on("exit", function()
    self:ended()
    if opts.on_exit then opts.on_exit(program:status()) end
  end)
  win:focus()
  return program
end
