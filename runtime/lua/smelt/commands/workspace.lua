-- /workspace and /access: the checkouts and directories of this session. Both
-- list what is attached, and find directories to add with a fuzzy picker.

local interactive = smelt.frontend.is_interactive()
local picker = interactive and smelt.ui.declare("workspace.picker", { host = "picker" })
local glyphs = require("smelt.chrome.glyphs")
local directories = interactive and require("smelt.widgets.directory_picker")
local search = interactive and require("smelt.widgets.search")
local spans = require("smelt.widgets.spans")

local function basename(path) return smelt.path.basename(path) or path end

local function update(action, path)
  local ok, err = action(path)
  if not ok then error(err, 0) end
  smelt.notify.success("workspace updated: " .. spans.path(path))
end

local function choose(items)
  if #items == 0 then return smelt.notify.info("nothing to remove") end
  local result = smelt.picker.new({
    name = picker, placement = "prompt_docked", items = items,
  }):wait()
  if result and result.action == "enter" then return result.item end
end

-- `spec.rows()` lists `{ label, description, path, current?, removable?,
-- select? }`, `spec.remove` removes one by path, and `spec.add` lists the
-- `{ action, label, source, run }` ways to add a directory.
local function register(name, spec)
  local adders = {}
  for _, adder in ipairs(spec.add) do adders[adder.action] = adder end

  local function attached(rows)
    local exclude = {}
    for _, row in ipairs(rows) do exclude[row.path] = true end
    return exclude
  end

  local function add(adder, rows)
    local path = directories.pick({ name = picker, source = adder.source, exclude = attached(rows) })
    if path then update(adder.run, path) end
  end

  local function removable_rows(rows)
    local removable = {}
    for _, row in ipairs(rows) do
      if row.removable then removable[#removable + 1] = row end
    end
    return removable
  end

  local function complete(query, limit, args)
    local adder = adders[args[1]]
    if adder then return directories.matches(adder.source, attached(spec.rows()), query, limit) end
    if args[1] == "remove" then return search.named(removable_rows(spec.rows()), query) end
    return { items = {} }
  end

  smelt.cmd.register(name, function(ctx)
    local args = ctx.args
    local action, path = args[1], args[2]
    local adder = adders[action]
    local can_pick = interactive and ctx.source ~= "control"
    if #args > 2 or (action and not adder and action ~= "remove") or (not path and not can_pick) then
      local usage = can_pick and ("[" .. spec.usage .. " [PATH]]") or (spec.usage .. " PATH")
      error("usage: /" .. name .. " " .. usage, 0)
    end
    if path then return update(adder and adder.run or spec.remove, path) end

    local rows = spec.rows()
    if adder then return add(adder, rows) end
    local function remove()
      local row = choose(removable_rows(rows))
      if row then update(spec.remove, row.path) end
    end
    if action then return remove() end

    local items, removable = {}, false
    for i, row in ipairs(rows) do
      items[i] = row
      removable = removable or row.removable
    end
    for _, entry in ipairs(spec.add) do
      items[#items + 1] = {
        prefix = glyphs.more .. " ", prefix_style = { fg = "SmeltAccent" }, label = entry.label,
        select = function() add(entry, rows) end,
      }
    end
    if removable then
      items[#items + 1] = { prefix = "- ", label = spec.remove_label, select = remove }
    end
    local item = choose(items)
    if item and item.select then item.select() end
  end, {
    description = spec.description, spec = { args = "ACTION PATH" }, complete = interactive and { [2] = complete } or nil,
    busy = "reject", headless = true, control = true,
  })
end

local function switch(path)
  local ok, err = smelt.session.switch_cwd(path)
  if not ok then smelt.notify.error(err) end
end

register("workspace", {
  description = "switch between, add or remove projects in this session", usage = "add|remove",
  rows = function()
    local rows = {}
    for i, project in ipairs(smelt.workspace.projects()) do
      rows[i] = {
        label = project.label, description = spans.path(project.root), path = project.root,
        current = project.active,
        removable = not project.active,
        select = not project.active and function() switch(project.root) end or nil,
      }
    end
    return rows
  end,
  add = { { action = "add", label = "add project", source = "checkouts", run = smelt.workspace.attach } },
  remove = smelt.workspace.detach, remove_label = "remove a project",
})

local function grant(access)
  return function(path) return smelt.permissions.grant_directory(path, access) end
end

-- What selecting a granted directory offers.
local function edit_grant(path, access)
  local other = access == "read" and "write" or "read"
  local item = choose({
    { label = "change to " .. other .. " access", run = grant(other) },
    { label = "revoke access", run = smelt.permissions.revoke_directory },
  })
  if item then update(item.run, path) end
end

register("access", {
  description = "manage session directory access without adding projects", usage = "add|read|remove",
  rows = function()
    local rows = {}
    for _, project in ipairs(smelt.workspace.projects()) do
      rows[#rows + 1] = {
        label = project.label, description = "project  " .. spans.path(project.root), path = project.root,
        select = function() smelt.notify.info("access comes from the project; manage it with /workspace") end,
      }
    end
    for _, entry in ipairs(smelt.permissions.directories()) do
      rows[#rows + 1] = {
        label = basename(entry.root), path = entry.root, removable = true,
        description = (entry.access == "read" and "read     " or "write    ") .. spans.path(entry.root),
        select = function() edit_grant(entry.root, entry.access) end,
      }
    end
    return rows
  end,
  add = {
    { action = "add", label = "grant write access", source = "directories", run = grant("write") },
    { action = "read", label = "grant read access", source = "directories", run = grant("read") },
  },
  remove = smelt.permissions.revoke_directory, remove_label = "revoke access",
})
