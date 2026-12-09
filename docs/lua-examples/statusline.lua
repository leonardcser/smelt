-- Three extra statusline sources: a cwd label, a git branch pill, and
-- a clock. Each source returns a list of items appended to the
-- statusline's left strip (or right strip when `align_right = true`).
--
-- Items are `smelt.bar.Item`s, the same shape the built-in sources return:
--   text        (required) - the rendered string
--   style       (optional) - { fg, bg, hl_group, bold, italic, dim, ... }
--   priority    (optional) - higher = more droppable when line is tight
--   truncatable (optional) - if true, the item shrinks before being dropped
--   separated   (optional) - prefix the separator when not first in its strip
--   align_right (optional) - push to the right strip

local branch, checked_at = nil, nil

-- Sources render synchronously, so refresh the branch in a task and show
-- the last known value meanwhile.
local function git_branch()
  local now = smelt.time.monotonic_ms()
  if checked_at == nil or now - checked_at >= 2000 then
    checked_at = now
    smelt.spawn(function()
      local repo = smelt.git.repo()
      branch = repo and repo.branch
    end)
  end
  return branch
end

smelt.statusline:add("cwd", function()
  return { {
    text = " " .. smelt.path.display(smelt.os.cwd()) .. " ",
    style = { fg = 75, bold = true },
    priority = 0,
    truncatable = true,
  } }
end)

smelt.statusline:add("git_branch", function()
  local branch = git_branch()
  if not branch then return {} end
  return { {
    text = " " .. branch .. " ",
    style = { fg = 114 },
    priority = 1,
    separated = true,
  } }
end)

smelt.statusline:add("clock", function()
  return { {
    text = smelt.time.format("%H:%M"),
    style = { fg = 245 },
    priority = 2,
    align_right = true,
  } }
end)
