-- `/cmd <arg>`: show a usage hint and offer paths for typed operands.

local paths = require("smelt.completers.paths")
local file_row = require("smelt.widgets.file_row")

-- Both keys fill the operand with the selected row; Enter then runs the
-- command. With the picker closed, Enter runs the text as typed.
smelt.prompt.register_completer({
  input = "command",
  loading_poll_ms = 16, poll_ms = 16,
  detect = function(text, cpos)
    local cmd, start = text:match("^/(%S+)%s+()")
    if not cmd or cpos < start - 1 or text:find("\n", 1, true) then return end
    local arg = __smelt_internal.cmd.__operand(cmd, text:sub(start, cpos))
    if arg then return start - 1 + arg.start, arg end
  end,
  matches = function(_, _, _, limit, arg)
    local page
    if type(arg.provider) == "function" then
      page = arg.provider(arg.query, limit, arg.args)
    else
      page = paths.matches(arg.query, limit, arg.provider)
    end
    -- An unmatched path is valid input, not an error row.
    return { items = page.items, searching = page.searching, scanning = page.scanning, highlight = page.highlight }
  end,
  render = file_row.row,
  accept = function(item, anchor, action, arg)
    local path = paths.item_path(item)
    if path:find("[\r\n]") then return end
    if path:sub(1, 1) == "-" then path = "./" .. path end
    if not arg.raw then path = paths.quote_path_token(path) end
    if item.root then smelt.files.accept(item) end
    smelt.prompt.replace_range(anchor, smelt.prompt.cursor(), path)
    if action == "enter" then smelt.prompt.submit() end
  end,
})

local ns = smelt.ns("cmd_arg_placeholder")

local function prompt_buf()
  local win = smelt.prompt.win
  return win and win:buf()
end

local function find_cmd(text, cpos)
  if text:find("\n", 1, true) then return nil end
  local name = text:match("^/(%S+)%s+$")
  if not name then return nil end
  local prefix_len = 1 + #name + 1 -- "/" + name + " "
  if cpos < prefix_len then return nil end
  for _, c in ipairs(smelt.cmd.list()) do
    if c.name == name then return c end
  end
  return nil
end

-- Yields when the session has to answer.
local function command_args(cmd)
  if not cmd.args_fn then return cmd.args end
  local ok, args = pcall(cmd.args_fn)
  if not ok or type(args) ~= "table" then return cmd.args end
  for i = 1, #args do
    if type(args[i]) ~= "string" then return cmd.args end
  end
  return args
end

local function build_placeholder(args, max_width)
  if max_width <= 4 then return nil end

  -- Free-text hint: <question>, <focus>, etc.
  if #args == 1 then
    local a = args[1]
    if a:sub(1, 1) == "<" and a:sub(-1) == ">" then
      if #a <= max_width then return a end
      return nil
    end
  end

  -- Finite choice set: [low|medium|high]
  local full = "[" .. table.concat(args, "|") .. "]"
  if #full <= max_width then return full end
  for i = #args, 1, -1 do
    local truncated = "[" .. table.concat(args, "|", 1, i) .. "|…]"
    if #truncated <= max_width then return truncated end
  end
  return nil
end

-- Counts the updates, so one that waited for its arguments knows it is late.
local latest = 0

local function show(cmd, text)
  local current = latest
  local args = command_args(cmd)
  if latest ~= current or not args or #args == 0 then return end
  local buf = prompt_buf()
  if not buf then return end

  local win = smelt.prompt.win
  local content_width = win and win:content_width()
  if not content_width then return end

  local available = math.max(0, content_width - #text)
  local placeholder = build_placeholder(args, available)
  if not placeholder then return end

  local line = buf:line(1) or ""
  buf:mark(ns, 1, #line, {
    virt_text = placeholder,
    style = "GhostText",
  })
end

local function update()
  latest = latest + 1
  local buf = prompt_buf()
  if not buf then return end
  buf:clear_ns(ns)
  local text = __smelt_internal.prompt.__command_text()
  local cmd = text and find_cmd(text, smelt.prompt.cursor())
  if cmd then smelt.spawn(function() show(cmd, text) end) end
end

local win = smelt.prompt.win
win:on("text_changed", update)
win:on("resized", update)
smelt.signal.on("model", update)
smelt.events.on("cmd_pre", function()
  latest = latest + 1
  local buf = prompt_buf()
  if buf then buf:clear_ns(ns) end
end)
