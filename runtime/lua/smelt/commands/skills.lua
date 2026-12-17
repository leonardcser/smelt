-- `/skills` - browse loaded skills, where they come from, and read one.

local glyphs = require("smelt.chrome.glyphs")
local spans = require("smelt.widgets.spans")
local kit = require("smelt.widgets.rows")

local browse = kit.browser("skills")
local SKILL = smelt.ui.declare("skills.body")
local MUTED = kit.MUTED

-- Where a skill comes from, as the user thinks of it.
local function origin(skill)
  if skill.source == "builtin" or skill.source == "command" then return skill.source end
  local cwd = smelt.os.cwd() or ""
  local location = skill.location or ""
  if cwd ~= "" and location:sub(1, #cwd + 1) == cwd .. "/" then return "project" end
  return "user"
end

local function render(skill, width)
  local narrow = width < 60
  return spans.cells(width, {
    { text = skill.name or "", w = not narrow and 18 or nil, flex = narrow },
    { text = origin(skill), w = 7, style = MUTED, min = 70 },
    { text = skill.description or "", flex = true, style = MUTED, min = 60 },
  })
end

local function preview(skill, width)
  local lines = {}
  for _, row in ipairs(smelt.text.wrap_prefixed(skill.description or "", width, { prefix = "", cont_prefix = "" })) do
    lines[#lines + 1] = { { text = row } }
  end
  lines[#lines + 1] = kit.blank()
  kit.add(lines, kit.kv(width, "from", origin(skill), { label_w = 8 }))
  kit.add(lines, kit.kv(width, "path", spans.path(skill.location), { label_w = 8, cut = "left" }))
  for _, shadow in ipairs(skill.shadowed or {}) do
    kit.add(lines, kit.kv(width, "shadows", spans.path(shadow.location), { label_w = 8, cut = "left", style = MUTED }))
  end
  return lines
end

local function show_skill(skill)
  local body = smelt.skills.body(skill.name)
  local buf = smelt.buf.new({ mode = "markdown", readonly = true })
  buf:set_source(body or "_No content._")
  local win = smelt.ui.text({ buf = buf, interactive = true }):configure({ hide_cursor = true })
  smelt.dialog.new({
    name = SKILL,
    kind = "view", placement = "page",
    title = "skills " .. glyphs.crumb .. " " .. skill.name,
    context = origin(skill),
    hints = { { "esc", "back" }, { "f1", "keys" } },
    panels = { { win, height = "fill" } },
    focus = win,
    scope = "dialog.view",
  }):wait()
end

local function open_skills()
  local cursor
  while true do
    local skills = smelt.skills.list()
    local picked
    picked, cursor = browse({
      title = "skills", context = #skills > 0 and tostring(#skills) or nil,
      items = skills, cursor = cursor, render = render, preview = preview,
      empty = { "no skills loaded", "add one as ~/.config/smelt/skills/<name>/skill.md" },
      hints = { { "enter", "read" }, { "f1", "keys" } },
    })
    if not picked then break end
    show_skill(picked)
  end
end

smelt.cmd.register("skills", function() smelt.spawn(open_skills) end, { desc = "show loaded skills" })
