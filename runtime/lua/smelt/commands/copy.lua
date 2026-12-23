-- Built-in /copy command. Copies recent conversation messages to the system clipboard.

local function usage()
  return "usage: /copy [--role user|assistant] [--headers] [N]"
end

local SPEC = {
  args = "N",
  flags = { { name = "role", short = "r", kind = "string" }, { name = "headers", kind = "boolean" } },
}

local function parse_args(args, flags)
  if #args > 1 or not (flags.role == nil or flags.role == "user" or flags.role == "assistant") then
    return nil, usage()
  end
  local count = 1
  if args[1] then
    count = args[1]:match("^%d+$") and tonumber(args[1])
    if not count or count < 1 then return nil, usage() end
  end
  return { count = count, role = flags.role, headers = flags.headers }, nil
end

local function select_messages(opts)
  local session = smelt.sessions.current()
  local selected, before = {}, nil
  repeat
    local page, err = session:messages({ view = "content", limit = 200, before = before })
    if not page then return nil, err end
    for i = #page.rows, 1, -1 do
      local row = page.rows[i]
      if #selected < opts.count and row.text ~= "" and (not opts.role or row.role == opts.role) then
        selected[#selected + 1] = row
      end
    end
    before = page.before
  until not before or #selected >= opts.count

  local out = {}
  for i = #selected, 1, -1 do
    out[#out + 1] = selected[i]
  end
  return out
end

local function role_label(role)
  if role == "user" then return "User" end
  if role == "assistant" then return "Assistant" end
  return tostring(role or "Message")
end

local function format_messages(rows, headers)
  if #rows == 1 and not headers then
    return rows[1].text
  end

  local parts = {}
  for _, row in ipairs(rows) do
    parts[#parts + 1] = role_label(row.role) .. ":\n" .. row.text
  end
  return table.concat(parts, "\n\n")
end

local function copy_messages(ctx)
  local opts, err = parse_args(ctx.args, ctx.flags)
  if not opts then
    smelt.notify.error(err, "copy")
    return
  end

  local rows, select_err = select_messages(opts)
  if not rows then
    smelt.notify.error(select_err, "copy")
    return
  end
  if #rows == 0 then
    if opts.role then
      smelt.notify.error("no " .. opts.role .. " messages to copy", "copy")
    else
      smelt.notify.error("no messages to copy", "copy")
    end
    return
  end

  local text = format_messages(rows, opts.headers)
  local ok, write_err = pcall(smelt.clipboard.write, text)
  if not ok then
    smelt.notify.error("clipboard write failed: " .. tostring(write_err), "copy")
    return
  end

  local suffix = #rows == 1 and "message" or "messages"
  smelt.notify.success("copied " .. tostring(#rows) .. " " .. suffix, "copy")
end

smelt.cmd.register("copy", copy_messages, {
  description = "copy recent conversation message(s) to clipboard",
  args = { "[--role user|assistant]", "[--headers]", "[N]" },
  spec = SPEC,
})

smelt.cmd.register("yank", copy_messages, {
  description = "alias for /copy",
  args = { "[--role user|assistant]", "[--headers]", "[N]" },
  spec = SPEC,
})

return {
  parse_args = parse_args,
  select_messages = select_messages,
  format_messages = format_messages,
}
