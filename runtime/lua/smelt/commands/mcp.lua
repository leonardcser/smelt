-- `/mcp` - MCP servers with their state, and the tools each one offers.

local glyphs = require("smelt.chrome.glyphs")
local spans = require("smelt.widgets.spans")
local kit = require("smelt.widgets.rows")

local browse = kit.browser("mcp")
local SERVER = smelt.ui.declare("mcp.server")
local MUTED = kit.MUTED

-- Status kind, the word for it and its glyph style.
local STATES = {
  connected = { "running", "connected" },
  connecting = { "waiting", "connecting" },
  error = { "failed", "failed" },
  disabled = { "stopped", "disabled" },
}

local function state(server)
  local kind = server.status and server.status.kind or "unknown"
  local s = STATES[kind] or { "stopped", kind }
  return s[1], s[2]
end

local function tool_count(server)
  local n = server.tool_count or #(server.tools or {})
  return n == 1 and "1 tool" or (n .. " tools")
end

local function render(server, width)
  local kind, word = state(server)
  local glyph, gstyle = glyphs.status(kind)
  local connected = server.status and server.status.kind == "connected"
  return spans.cells(width, {
    { text = glyph, style = gstyle },
    { text = server.name or "", w = width >= 60 and 14 or nil, flex = width < 60 },
    { text = word, w = 10, style = kind == "failed" and { fg = "ErrorMsg" } or MUTED },
    { text = connected and tool_count(server) or "", w = 8, align = "right", style = MUTED, min = 60 },
    { text = server.description or "", flex = true, style = MUTED, min = 80 },
  })
end

local function sorted_tools(server)
  local tools = {}
  for _, t in ipairs(server.tools or {}) do tools[#tools + 1] = t end
  table.sort(tools, function(a, b) return (a.name or "") < (b.name or "") end)
  return tools
end

local function wrapped(text, width, s)
  local lines = {}
  for _, row in ipairs(smelt.text.wrap_prefixed(text, width, { prefix = "", cont_prefix = "" })) do
    lines[#lines + 1] = { { text = row, style = s } }
  end
  return lines
end

local function details(server, width)
  local lines = {}
  local status = server.status or {}
  if status.kind == "error" and (status.error or "") ~= "" then
    kit.add(lines, wrapped(glyphs.err .. " " .. status.error, width, { fg = "ErrorMsg" }))
  end
  if (server.description or "") ~= "" then kit.add(lines, wrapped(server.description, width)) end
  local info = server.server_info
  if info and info.name then
    lines[#lines + 1] = kit.kv(width, "server", info.name .. (info.version and (" " .. info.version) or ""), { label_w = 8 })[1]
  end
  local tools = sorted_tools(server)
  if #tools > 0 then
    local name_w = 8
    for _, t in ipairs(tools) do name_w = math.max(name_w, smelt.text.width(t.name or "")) end
    name_w = math.min(name_w, math.max(12, width // 2))
    lines[#lines + 1] = kit.blank()
    for _, t in ipairs(tools) do
      lines[#lines + 1] = spans.cells(width, {
        { text = t.name or "", w = name_w },
        { text = t.description or "", flex = true, style = MUTED, min = 50 },
      })
    end
  end
  return lines
end

local function summary(servers)
  local connected, failed = 0, 0
  for _, server in ipairs(servers) do
    local kind = server.status and server.status.kind
    if kind == "connected" then connected = connected + 1 elseif kind == "error" then failed = failed + 1 end
  end
  if #servers == 0 then return nil end
  local parts = { string.format("%d of %d connected", connected, #servers) }
  if failed > 0 then parts[2] = failed .. " failed" end
  return table.concat(parts, " " .. glyphs.sep .. " ")
end

local function show_server(server)
  local win = kit.body(function(width) return details(server, width) end)
  local _, word = state(server)
  smelt.dialog.new({
    name = SERVER,
    kind = "view", placement = "page",
    title = "MCP " .. glyphs.crumb .. " " .. server.name,
    context = server.status and server.status.kind == "connected" and tool_count(server) or word,
    hints = { { "esc", "back" }, { "f1", "keys" } },
    panels = { { win, height = "fill" } },
    focus = win,
    scope = "dialog.view",
  }):wait()
end

local function open_mcp()
  local cursor
  while true do
    local servers = smelt.mcp.list()
    local picked
    picked, cursor = browse({
      title = "MCP", context = summary(servers),
      items = servers, cursor = cursor, render = render, preview = details,
      empty = { "no MCP servers configured", "declare one with smelt.mcp.register in init.lua" },
      hints = { { "enter", "details" }, { "f1", "keys" } },
    })
    if not picked then break end
    show_server(picked)
  end
end

smelt.cmd.register("mcp", function() smelt.spawn(open_mcp) end, { desc = "show MCP servers and tools" })
