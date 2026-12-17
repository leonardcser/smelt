-- Built-in /export command. Copy conversation markdown to clipboard or write to a file.

local kit = require("smelt.widgets.choices")

local TARGET = smelt.ui.declare("export")

local function format_timestamp(ms)
  if ms == nil or ms <= 0 then ms = smelt.time.now_ms() end
  return smelt.time.format("%Y-%m-%dT%H:%M:%S", { at = ms })
end

local function slugify(title)
  if not title or title == "" then
    return "conversation"
  end
  local out = title:lower():gsub("[^%w%-]+", "-"):gsub("^%-+", ""):gsub("%-+$", "")
  if #out > 40 then
    out = out:sub(1, 40):gsub("%-+$", "")
  end
  if out == "" then
    return "conversation"
  end
  return out
end

local function file_stamp(ms)
  if ms == nil or ms <= 0 then ms = smelt.time.now_ms() end
  return smelt.time.format("%Y%m%d-%H%M%S", { at = ms })
end

local function default_export_path(info)
  local dir  = smelt.os.cwd()
  local slug = slugify(info.title)
  local stamp = file_stamp(info.created_at_ms)
  local base = string.format("%s/smelt-%s-%s.md", dir, slug, stamp)
  local path = base
  local n = 2
  while smelt.fs.stat(path) do
    path = base:gsub("%.md$", string.format("-%d.md", n))
    n = n + 1
  end
  return path
end

local function format_markdown(info, history)
  local parts = {}
  if info.title and info.title ~= "" then
    table.insert(parts, "# " .. info.title .. "\n")
  end

  local meta = {}
  local model = smelt.signal.get("model")
  if model then
    table.insert(meta, "**Model:** " .. model)
  end
  local cwd = smelt.os.cwd()
  if cwd and cwd ~= "" then
    table.insert(meta, "**CWD:** `" .. cwd .. "`")
  end
  local created = info.created_at_ms
  if created and created > 0 then
    table.insert(meta, "**Date:** " .. format_timestamp(created))
  end
  if #meta > 0 then
    table.insert(parts, table.concat(meta, " · ") .. "\n")
    table.insert(parts, "---\n")
  end

  local tool_results = {}
  for _, msg in ipairs(history) do
    if msg.role == "tool" and msg.tool_call_id and msg.content then
      tool_results[msg.tool_call_id] = { content = msg.content, is_error = msg.is_error }
    end
  end

  for _, msg in ipairs(history) do
    if msg.role == "system" then
      table.insert(parts, "## System\n")
      if msg.content then table.insert(parts, msg.content .. "\n") end
    elseif msg.role == "user" then
      table.insert(parts, "## User\n")
      if msg.content then table.insert(parts, msg.content .. "\n") end
    elseif msg.role == "assistant" then
      table.insert(parts, "## Assistant\n")
      if msg.content and msg.content ~= "" then
        table.insert(parts, msg.content .. "\n")
      end
      if msg.tool_calls then
        for _, call in ipairs(msg.tool_calls) do
          table.insert(parts, string.format("**Tool call:** `%s`\n", call["function"].name))
          table.insert(parts, "```json")
          table.insert(parts, call["function"].arguments)
          table.insert(parts, "```\n")
          local result = tool_results[call.id]
          if result then
            local tag = result.is_error and "Error" or "Result"
            table.insert(parts, string.format("**%s:**\n", tag))
            table.insert(parts, "```")
            table.insert(parts, result.content)
            table.insert(parts, "```\n")
          end
        end
      end
    end
  end

  return table.concat(parts, "\n")
end

smelt.cmd.register("export", function()
  local history, err = smelt.session.messages()
  if not history then
    smelt.notify.error("export failed: " .. err)
    return
  end
  if #history == 0 then
    smelt.notify.error("nothing to export")
    return
  end
  local info = smelt.session.info()

  smelt.spawn(function()
    local path = default_export_path(info)
    local options = kit.choices({
      { label = "copy to clipboard", desc = "markdown" },
      { label = "write to file", desc = path:match("([^/]+)$") or path },
    }, {
      on_submit = function(index)
        local dialog = smelt.dialog.current()
        if dialog then dialog:resolve({ index = index }) end
      end,
    })

    local picked = smelt.dialog.new({
      name    = TARGET,
      kind    = "sheet",
      title   = "export",
      context = #history .. " messages",
      hints   = { { "enter", "choose" }, { "?", "keys" } },
      focus   = options:win(),
      panels  = { { options:node() } },
    }):wait()

    if not picked or not picked.index then return end

    local markdown = format_markdown(info, history)
    if picked.index == 1 then
      smelt.clipboard.write(markdown)
      smelt.notify.success("conversation copied to clipboard")
    elseif picked.index == 2 then
      local ok, err = smelt.fs.write(path, markdown)
      if not ok then
        smelt.notify.error("export failed: " .. err)
        return
      end
      local name = path:match("([^/]+)$") or path
      smelt.notify.success("exported to " .. name)
    end
  end)
end, { desc = "copy conversation to clipboard" })
