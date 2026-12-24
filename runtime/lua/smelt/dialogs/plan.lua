-- Shows the question `plan`: a written plan to approve, keep or edit.

local choices = require("smelt.widgets.choices")

local TARGET = smelt.ui.declare("plan")

-- Let the user edit plan `text` full screen, and return it once they leave
-- the editor. Yields.
local function revise(label, text)
  local saved, waiting, task = text, true, nil
  local function commit(_, new)
    if not waiting then return "the plan is no longer under review" end
    saved = new
  end
  local file = require("smelt.editor").draft(label, text, commit, function() smelt.task.resume(task, true) end)
  if not file then return text end
  local ok, err = pcall(smelt.task.external, function(id) task = id end, { interactive = true })
  waiting = false
  if not ok then
    file:abandon()
    error(err, 0)
  end
  return saved
end

smelt.question.on("plan", function(data)
  local plan = data.plan
  while true do
    local action = choices.choose({
      name = TARGET, title = "plan", context = data.title,
      subject = { markdown = plan },
      items = {
        { label = "save draft",        description = "keep planning",           action = "draft" },
        { label = "approve",           description = "implement in read mode",  action = "approve" },
        { label = "approve and apply", description = "implement in write mode", action = "apply" },
        { label = "edit",              description = "revise before deciding",  action = "edit" },
      },
    })
    if action ~= "edit" then return { action = action, plan = plan } end
    plan = revise(data.title, plan)
  end
end)
