-- The glyphs smelt draws its chrome and status marks with, so every surface
-- uses the same rule, mark and arrow for the same meaning.

local M = {
  -- Lines and frames.
  h = "─", v = "│", dash = "╌",
  -- Status marks.
  ok = "✓", err = "×", warn = "!", info = "i", run = "●", idle = "○",
  -- Pointers and separators.
  ptr = "›", crumb = "›", sep = "·", ell = "…", more = "+",
  up = "↑", down = "↓",
  -- The prompt's stash and queue rows.
  stash = "◌", now = "»", next = "›",
  -- Meters.
  block = "█", shade = "░",
  -- A linked worktree.
  worktree = "⎇",
}

-- The mark and color of a process or task state.
function M.status(kind)
  if kind == "running" then return M.run, { fg = "SmeltSuccess" } end
  if kind == "ok" then return M.ok, { fg = "Comment" } end
  if kind == "failed" then return M.err, { fg = "ErrorMsg" } end
  if kind == "waiting" then return M.idle, { fg = "WarningMsg" } end
  return M.idle, { fg = "Comment" }
end

return M
