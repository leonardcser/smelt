local picker = smelt.ui.declare("projects.picker", { host = "picker" })

local function update(action, path)
  local ok, err = action(path)
  if not ok then return smelt.notify.error(err) end
  smelt.notify.info("workspace updated: " .. path)
end

local function choose(items)
  if #items == 0 then return smelt.notify.info("nothing to remove") end
  local result = smelt.picker.new({ name = picker, items = items, placement = "prompt_docked" }):wait()
  if result and result.action == "enter" then return result.item end
end

local function register(name, spec)
  smelt.cmd.register(name, function(_, args)
    if #args == 2 and spec.actions[args[1]] then return update(spec.actions[args[1]], args[2]) end
    if #args > 1 or (#args == 1 and args[1] ~= "remove") then
      return smelt.notify.error("usage: /" .. name .. " " .. spec.usage)
    end
    local items, removable = {}, {}
    for _, entry in ipairs(spec.list()) do
      local row = {
        label = (entry.label or entry.access) .. (entry.active and "*" or ""),
        label_style = entry.active and { fg = "SmeltAccent" } or nil,
        description = smelt.path.display(entry.root), path = entry.root, active = entry.active,
      }
      items[#items + 1] = row
      if not entry.active then removable[#removable + 1] = row end
    end
    if #args == 0 then
      for _, row in ipairs(spec.prompts) do items[#items + 1] = row end
      if #removable > 0 then items[#items + 1] = { label = "remove...", remove = true } end
      local item = choose(items)
      if not item or item.active then return end
      if item.prompt then
        smelt.prompt.set_text(item.prompt)
        return smelt.prompt.set_cursor(#item.prompt + 1)
      end
      if not item.remove then return spec.select(item.path) end
    end
    local item = choose(removable)
    if item then update(spec.actions.remove, item.path) end
  end, { desc = spec.desc, spec = { args = "ACTION PATH" }, busy = "reject" })
end

register("projects", {
  desc = "switch, add or remove workspace projects", usage = "add|remove PATH",
  list = smelt.workspace.projects,
  prompts = { { label = "add project...", prompt = "/projects add " } },
  actions = { add = smelt.workspace.attach, remove = smelt.workspace.detach },
  select = function(path)
    local ok, err = smelt.session.switch_cwd(path)
    if not ok then smelt.notify.error(err) end
  end,
})

register("access", {
  desc = "manage session directory access without adding projects", usage = "add|read|remove PATH",
  list = smelt.permissions.directories,
  prompts = {
    { label = "grant directory access...", prompt = "/access add " },
    { label = "read-only directory...", prompt = "/access read " },
  },
  actions = {
    add = function(path) return smelt.permissions.grant_directory(path, "write") end,
    read = function(path) return smelt.permissions.grant_directory(path, "read") end,
    remove = smelt.permissions.revoke_directory,
  },
  select = function(path)
    local text = "/access remove " .. string.format("%q", path)
    smelt.prompt.set_text(text)
    smelt.prompt.set_cursor(#text + 1)
  end,
})
