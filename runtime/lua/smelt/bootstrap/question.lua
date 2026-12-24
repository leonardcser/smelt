-- Questions of the session to its user. The session keeps each one as a name
-- and data; every UI that shows the session opens its own dialog for it, and
-- the first answer closes them all.

local internal = __smelt_internal

local dialogs = {}
-- The tasks that show a question, by request.
local showing = {}

--- Ask the user and wait for the answer. `name` picks the dialog, which each
--- UI registers with `smelt.question.on`; `data` is what it shows, made of
--- plain values. Returns nil when the user dismisses the question or no UI
--- knows it. Call it from a task.
---@type fun(name: string, data: any): any
function smelt.question.ask(name, data)
  internal.require_yieldable("smelt.question.ask")
  local id, request
  local ok, answer = pcall(smelt.task.external, function(task)
    id = internal.question.__open(name, data, task)
    request = "question:" .. id
    internal.question.show(request, name, data)
  end, { interactive = true })
  if id then
    internal.question.__close(id)
    internal.question.hide(request)
  end
  if not ok then error(answer, 0) end
  return answer
end

--- Show questions of kind `name` with `dialog(data)`, which runs as a task and
--- returns the answer, or nil when the user dismisses it. Its task is cancelled
--- once the question is settled elsewhere. An existing dialog is covered until
--- the returned `Reg` is removed.
---@type fun(name: string, dialog: fun(data: any): any): smelt.Reg
function smelt.question.on(name, dialog)
  local entry = { show = dialog, covered = dialogs[name] }
  dialogs[name] = entry
  return smelt.reg.new(function()
    if dialogs[name] == entry then
      dialogs[name] = entry.covered
      return
    end
    local above = dialogs[name]
    while above and above.covered ~= entry do above = above.covered end
    if above then above.covered = entry.covered end
  end)
end

-- Opens the dialog of a pending question. A question without one waits for
-- another UI.
function internal.question.show(request, name, data)
  if not smelt.frontend.shows_ui() then return end
  local dialog = dialogs[name]
  if not dialog then
    smelt.notify.warn("this UI cannot show the question `" .. name .. "`")
    return
  end
  showing[request] = smelt.spawn(function()
    local ok, answer = pcall(dialog.show, data)
    if not showing[request] then return end
    showing[request] = nil
    if not ok then
      smelt.notify.error("question `" .. name .. "`: " .. tostring(answer))
      answer = nil
    end
    internal.question.__answer(request, answer)
  end)
end

function internal.question.hide(request)
  local task = showing[request]
  showing[request] = nil
  if task then task:remove() end
end
