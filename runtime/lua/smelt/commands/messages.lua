-- Built-in /messages command. Full-body log of Lua errors, warnings, and notices.

local TARGET = smelt.ui.declare("messages", { host = "viewer", panels = { "entries" } })

smelt.keymap.scope("messages", {
  desc = "/messages dialog",
  extends = "dialog.view",
  actions = { clear = "Clear recorded messages and close" },
  keys = { { "n", "c", "clear" } },
})

local function format_lines(entries)
  if #entries == 0 then
    return { "  (no messages)" }
  end
  local lines = {}
  for i, e in ipairs(entries) do
    if i > 1 then table.insert(lines, "") end
    local repeats = e.count > 1 and string.format(" ×%d", e.count) or ""
    table.insert(lines, string.format("[%s] %s%s", e.kind, e.source, repeats))
    for body_line in (e.full or e.summary):gmatch("([^\n]*)\n?") do
      table.insert(lines, "  " .. body_line)
    end
    if lines[#lines] == "  " then -- gmatch trailing empty line on trailing newline
      table.remove(lines, #lines)
    end
  end
  return lines
end

smelt.cmd.register("messages", function()
  smelt.spawn(function()
    local entries = smelt.messages.list()
    smelt.ui.show({
      name       = TARGET, data = entries,
      title      = string.format("messages (%d)", #entries),
      max_height = "50%",
      panels     = { { function(ctx)
        return smelt.ui.text({ lines = format_lines(ctx.data), interactive = true })
      end, name = "entries" } },
      scope      = "messages",
      actions    = {
        clear = function(dialog) smelt.messages.clear(); dialog:close() end,
      },
    }):wait()
  end)
end, { desc = "show recorded messages (errors, warnings)" })
