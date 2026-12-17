-- Managed git worktree command. `/worktree <name> [--base <ref>]` creates or
-- enters a smelt-managed worktree and switches the session into it.

local declare = smelt.ui.declare
local TARGET = declare("worktree", { panels = { "status" } })
local PICKER = declare("worktree.picker", { host = "picker" })
local label_value = smelt.label_value

smelt.keymap.scope("worktree.status", {
  desc = "/worktree viewer",
  extends = "dialog.viewer",
  actions = { copy = "Copy worktree status" },
  keys = { { "n", "y", "copy" } },
})

local DIM = { fg = "Comment" }
local HEAD = { fg = "SmeltAccent", bold = true }
local VALUE = { fg = "Normal" }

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

local function line(text, style)
  return { { text = text, style = style or VALUE } }
end

local function add_header(lines, text)
  if #lines > 0 then lines[#lines + 1] = line("") end
  lines[#lines + 1] = line(text, HEAD)
end

local function add_kv(lines, plain, label, value, width)
  value = value == nil and "(none)" or tostring(value)
  plain[#plain + 1] = label .. "  " .. value
  for _, row in ipairs(label_value.styled_lines(label, value, width, {
    label_width = 8,
    label_style = DIM,
    value_style = VALUE,
  })) do
    lines[#lines + 1] = row
  end
end

local function show_status()
  local info = smelt.session.info()
  local wt = info.worktree or {}
  local width = label_value.initial_dialog_width(88)
  local lines, plain = {}, {}

  add_header(lines, "worktree")
  add_kv(lines, plain, "managed", wt.managed and "true" or "false", width)
  add_kv(lines, plain, "name", wt.name, width)
  add_kv(lines, plain, "branch", wt.branch, width)
  add_kv(lines, plain, "project", wt.project, width)
  add_kv(lines, plain, "path", wt.path, width)
  add_kv(lines, plain, "cwd", smelt.os.cwd(), width)

  add_header(lines, "usage")
  lines[#lines + 1] = line("/worktree <name> [--base <ref>]", VALUE)
  lines[#lines + 1] = line("/wt <name> [-b <ref>]", VALUE)
  lines[#lines + 1] = line("names may contain spaces and are normalized by smelt", DIM)
  plain[#plain + 1] = usage()
  plain[#plain + 1] = "/wt <name> [-b <ref>]"

  smelt.dialog.new({
    name = TARGET,
    title = "worktree",
    max_height = "70%",
    panels = { { function()
      return smelt.ui.text({ lines = lines, interactive = true, wrap = false })
    end, name = "status" } },
    scope = "worktree.status",
    actions = {
      copy = function()
        smelt.clipboard.write(table.concat(plain, "\n") .. "\n")
        smelt.notify.success("worktree status copied")
      end,
    },
  })
end

local glyphs = require("smelt.chrome.glyphs")
local spans = require("smelt.widgets.spans")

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
        prefix = "  ", action = "switch", name = wt.name, path = wt.path,
      }
    end
  end
  rows[#rows + 1] = {
    label = current and (current.name or current.branch) or "main checkout",
    description = "current  " .. display(current and current.path or cwd),
    search_terms = "current " .. cwd,
    prefix = glyphs.run .. " ", prefix_style = { fg = "SmeltSuccess" },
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

