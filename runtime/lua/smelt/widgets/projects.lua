-- The projects a tool switches between, such as the checkouts of /diff.
-- Shown in the tool's title (see `smelt.chrome.header`).

local glyphs = require("smelt.chrome.glyphs")

---@class smelt.widgets.Projects
---@field index integer The shown project; 0 shows all of them.
local Projects = {}
Projects.__index = Projects

local M = {}

local MUTED = { fg = "Comment" }

-- `list` is `{ { label, root, ... }, ... }`, as `smelt.workspace.projects()`
-- returns. `opts.all` starts with all projects shown together, and
-- `opts.changed()` runs after a switch.
function M.new(list, opts)
  return setmetatable({ list = list, all = opts.all, index = opts.all and 0 or 1, changed = opts.changed }, Projects)
end

-- The shown project, or nil for all of them or when there is none.
function Projects:current()
  return self.list[self.index]
end

-- Whether there is anything to switch to.
function Projects:several()
  return #self.list > 1
end

-- What the title says after the tool's name: the shown project and its place,
-- or nothing when there is no choice.
function Projects:spans()
  if not self:several() then return {} end
  local project = self:current()
  local label = project and project.label:gsub("%c", " ") or "all projects"
  local out = { { text = glyphs.sep .. "  ", style = MUTED }, { text = label, style = { fg = false } } }
  if project then out[3] = { text = " " .. self.index .. "/" .. #self.list, style = MUTED } end
  return out
end

-- Show the project `step` places on, passing "all projects" if it is offered.
function Projects:cycle(step)
  if not self:several() then return end
  local first = self.all and 0 or 1
  self.index = first + (self.index - first + step) % (#self.list + 1 - first)
  self.changed()
end

return M
