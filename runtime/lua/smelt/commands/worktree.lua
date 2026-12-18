-- Managed git worktree command. `/worktree <name> [--base <ref>]` creates or
-- enters a smelt-managed worktree and switches the session into it.

local glyphs = require("smelt.chrome.glyphs")
local kit = require("smelt.widgets.rows")
local spans = require("smelt.widgets.spans")

local declare = smelt.ui.declare
local TARGET = declare("worktree", { host = "viewer", panels = { "status" } })
local PICKER = declare("worktree.picker", { host = "picker" })

smelt.keymap.scope("worktree.status", {
  desc = "/worktree viewer",
  extends = "dialog.view",
  actions = { copy = "Copy worktree status" },
  keys = { { "n", "y", "copy" } },
})

local function trim(s)
  return (s or ""):gsub("^%s+", ""):gsub("%s+$", "")
end

local function usage()
  return "usage: /worktree <name> [--base <ref>]"
end

local SPEC = { args = "NAME", flags = { { name = "base", short = "b", kind = "string" } } }

local function notify_entered(info)
  local name = info.name or info.branch or info.path or "worktree"
  smelt.notify.success("entered worktree " .. name)
end

local function enter(spec)
  local info, err = smelt.worktree.enter(spec)
  if not info then
    smelt.notify.error(err)
    return
  end
  notify_entered(info)
end

local USAGE = { "/worktree <name> [--base <ref>]", "/wt <name> [-b <ref>]" }

local function status_lines(rows, width)
  local lines = {}
  for _, row in ipairs(rows) do kit.add(lines, kit.kv(width, row[1], row[2])) end
  kit.add(lines, { kit.blank(), kit.section("usage", width) })
  for _, text in ipairs(USAGE) do lines[#lines + 1] = { { text = text } } end
  lines[#lines + 1] = kit.note("names may contain spaces and are normalized by smelt")
  return lines
end

local function plain_text(rows)
  local out = {}
  for _, row in ipairs(rows) do out[#out + 1] = row[1] .. "  " .. row[2] end
  for _, text in ipairs(USAGE) do out[#out + 1] = text end
  return table.concat(out, "\n") .. "\n"
end

local function show_status()
  local wt = smelt.session.info().worktree or {}
  local rows = {}
  local function row(label, value)
    if value and value ~= "" then rows[#rows + 1] = { label, value } end
  end
  row("managed", wt.managed and "yes" or "no")
  row("name", wt.name)
  row("branch", wt.branch)
  row("project", wt.project)
  row("path", wt.path)
  row("cwd", smelt.os.cwd())
  smelt.ui.show({
    name = TARGET, data = wt,
    kind = "view", height = "fit",
    title = "worktree",
    context = wt.name,
    hints = { { action = "copy" }, { "f1", "keys" } },
    panels = { { function()
      return (kit.body(function(width) return status_lines(rows, width) end))
    end, name = "status" } },
    scope = "worktree.status",
    actions = {
      copy = function()
        smelt.clipboard.write(plain_text(rows))
        smelt.notify.success("worktree status copied")
      end,
    },
  })
end

local display = spans.path

-- Rows: other worktrees first (closest to the prompt), then the checkout in
-- use, then the create row. A query that names no worktree offers to create it.
local function picker_rows(query, worktrees, list_error)
  local cwd = smelt.os.cwd()
  local rows, current = {}, nil
  for _, wt in ipairs(worktrees or {}) do
    if wt.current then current = wt
    else
      local base = wt.base and wt.base ~= "" and ("from " .. wt.base .. "  ") or ""
      rows[#rows + 1] = {
        label = wt.name or wt.branch or wt.path,
        description = base .. display(wt.path),
        search_terms = table.concat({ wt.name or "", wt.branch or "", wt.path or "" }, " "),
        action = "switch", name = wt.name, path = wt.path,
      }
    end
  end
  rows[#rows + 1] = {
    label = current and (current.name or current.branch) or "main checkout",
    description = display(current and current.path or cwd),
    search_terms = "current " .. cwd,
    current = true,
    action = "status",
  }
  if not worktrees then
    rows[#rows + 1] = { label = "could not list worktrees", description = list_error, action = "error", _synthetic = true }
  end

  query = (query or ""):gsub("^%s+", ""):gsub("%s+$", "")
  if query ~= "" then
    local order = smelt.fuzzy.rank(rows, query)
    local ranked, exact = {}, false
    for _, i in ipairs(order) do
      ranked[#ranked + 1] = rows[i]
      if rows[i].name == query then exact = true end
    end
    if not exact then
      ranked[#ranked + 1] = {
        label = "create " .. query, description = "new worktree from main",
        prefix = glyphs.more .. " ", prefix_style = { fg = "SmeltAccent" },
        action = "create", name = query,
      }
    end
    return ranked
  end
  rows[#rows + 1] = {
    label = "new worktree", description = "type a name",
    prefix = glyphs.more .. " ", prefix_style = { fg = "SmeltAccent" },
    action = "new",
  }
  return rows
end

local function switch_to(path)
  local switched, err = smelt.session.switch_cwd(path)
  if not switched then
    smelt.notify.error(err)
    return
  end
  smelt.notify.success("entered worktree " .. path)
end

local function open_picker()
  local worktrees, list_error = smelt.worktree.list()
  local result = smelt.picker.new({
    name = PICKER,
    title = "worktrees",
    placement = "prompt_docked",
    provider = function(query) return { items = picker_rows(query, worktrees, list_error) } end,
    item_key = function(item) return item.action .. ":" .. (item.name or item.label) end,
  }):wait()
  if not result or result.action ~= "enter" then return end

  local item = result.item or {}
  if item.action == "switch" and item.path and item.path ~= "" then
    switch_to(item.path)
  elseif item.action == "create" then
    smelt.spawn(function() enter({ name = item.name }) end)
  elseif item.action == "new" then
    smelt.prompt.set_text("/worktree ")
    smelt.prompt.set_cursor(#"/worktree " + 1)
  elseif item.action == "status" then
    show_status()
  end
end

local function command(text, args, flags)
  if trim(text) == "" then
    open_picker()
    return
  end
  local name = trim(table.concat(args, " "))
  if name == "" then
    smelt.notify.error("worktree name is required\n" .. usage())
    return
  end
  enter({ name = name, base = flags.base })
end

smelt.cmd.register("worktree", command, {
  desc = "create or enter a managed git worktree",
  args = { "<name> [--base <ref>]" },
  spec = SPEC,
})

smelt.cmd.register("wt", command, {
  desc = "create or enter a managed git worktree",
  args = { "<name> [-b <ref>]" },
  spec = SPEC,
})

