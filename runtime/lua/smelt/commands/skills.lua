-- `/skills` - browse loaded skills, where they come from, and read one.

local glyphs = require("smelt.chrome.glyphs")
local spans = require("smelt.widgets.spans")
local rows = require("smelt.widgets.rows")

local browse = rows.browser("skills")
local SKILL = smelt.ui.declare("skills.body")
local MUTED = rows.MUTED

-- Where a skill comes from, as the user thinks of it.
local function origin(skill)
  if skill.source == "builtin" or skill.source == "command" then return skill.source end
  local cwd = smelt.os.cwd() or ""
  local location = skill.location or ""
  if cwd ~= "" and location:sub(1, #cwd + 1) == cwd .. "/" then return "project" end
  return "user"
end

local function render(skill, width)
  return { cells = {
    { name = "name", text = skill.name or "", w = 18, flex = width < 60 },
    { name = "origin", text = origin(skill), w = 7, style = { fg = "Comment" }, min = 70 },
    { name = "description", text = skill.description or "", flex = true, style = { fg = "Comment" }, min = 60 },
  } }
end

local function preview(skill, width)
  local lines = {}
  for _, row in ipairs(smelt.text.wrap_prefixed(skill.description or "", width, { prefix = "", cont_prefix = "" })) do
    lines[#lines + 1] = { { text = row } }
  end
  lines[#lines + 1] = rows.blank()
  rows.add(lines, rows.kv(width, "from", origin(skill), { label_w = 8 }))
  rows.add(lines, rows.kv(width, "path", spans.path(skill.location), { label_w = 8, cut = "left" }))
  for _, shadow in ipairs(skill.shadowed or {}) do
    rows.add(lines, rows.kv(width, "shadows", spans.path(shadow.location), { label_w = 8, cut = "left", style = MUTED }))
  end
  return lines
end

local function detail(skill)
  local buf = smelt.buf.new({ mode = "markdown", readonly = true })
  smelt.spawn(function() buf:set_source(smelt.skills.body(skill.name) or "_No content._") end)
  local win = smelt.ui.text({ buf = buf, interactive = true }):configure({ hide_cursor = true })
  return {
    name = SKILL,
    kind = "view",
    title = "skills " .. glyphs.crumb .. " " .. skill.name,
    context = origin(skill),
    hints = { { "esc", "back" }, { "f1", "keys" } },
    panels = { { win, height = "fill" } },
    focus = win,
    scope = "dialog.view",
  }
end

local function open_skills()
  local skills = smelt.skills.list()
  browse({
    title = "skills", context = #skills > 0 and tostring(#skills) or nil,
    items = skills, render = render, preview = preview, detail = detail,
    empty = { "no skills loaded", "add one as ~/.config/smelt/skills/<name>/skill.md" },
    hints = { { "enter", "read" }, { "f1", "keys" } },
  })
end

smelt.cmd.register("skills", function() smelt.spawn(open_skills) end, { description = "show loaded skills" })
