-- User-defined custom commands. Scans `~/.config/smelt/commands` for `*.md` files
-- and registers a `/<name>` command per file; re-reads on each invocation.
--
-- Each file may carry YAML frontmatter with `description`, model/sampling overrides,
-- and `agent_skill: true` to expose the static command body through `load_skill`.
-- Agent-loaded command skills refresh on `/reload`; they do not receive
-- slash-command arguments and do not evaluate shell output markers.
--
-- Shell output markers in the body:
--   ` ```!\n<script>\n``` ` - runs the script, replaces the fence with its output.
--   `!`<command>`` ` - inline; replaces the marker with stdout/stderr.
-- A leading backslash escapes the marker.

local MAX_COMMAND_FILE_BYTES = 200000

local function trim_trailing(s)
  return (s:gsub("[%s\n]+$", ""))
end

local function xml_escape_attr(s)
  return tostring(s or "")
      :gsub("&", "&amp;")
      :gsub('"', "&quot;")
      :gsub("<", "&lt;")
      :gsub(">", "&gt;")
end

local function render_cmd_output(script, result)
  local out = ""
  if result then
    out = result.stdout or ""
    if result.stderr and result.stderr ~= "" then
      if out ~= "" then out = out .. "\n" end
      out = out .. result.stderr
    end
  end
  out = trim_trailing(out)

  local attrs = {
    'command="' .. xml_escape_attr(script) .. '"',
    'cwd="' .. xml_escape_attr(smelt.os.cwd()) .. '"',
    'executed_by="smelt"',
    'source="custom_command"',
  }
  if result and result.exit_code ~= nil then
    attrs[#attrs + 1] = 'exit_code="' .. xml_escape_attr(result.exit_code) .. '"'
  end
  if result and result.timed_out then
    attrs[#attrs + 1] = 'timed_out="true"'
  end
  return "<command_output " .. table.concat(attrs, " ") .. ">\n" .. out .. "\n</command_output>"
end

local function exec_cmd(script)
  local r = smelt.process.run("sh", { "-c", script }, {})
  return render_cmd_output(script, r)
end

-- Leading whitespace is allowed; `!` must immediately follow the three backticks.
local function is_exec_fence(line)
  local trimmed = line:match("^%s*(.*)$") or ""
  if trimmed:sub(1, 3) ~= "```" then return false end
  return trimmed:sub(4, 4) == "!"
end

local function eval_inline_exec(line)
  local out = {}
  local i = 1
  local n = #line
  while i <= n do
    local s = line:find("!`", i, true)
    if not s then
      out[#out + 1] = line:sub(i)
      break
    end
    if s > 1 and line:sub(s - 1, s - 1) == "\\" then
      out[#out + 1] = line:sub(i, s - 2)
      out[#out + 1] = "!`"
      i = s + 2
    else
      out[#out + 1] = line:sub(i, s - 1)
      local e = line:find("`", s + 2, true)
      if not e then
        out[#out + 1] = "!`"
        i = s + 2
      else
        local cmd = line:sub(s + 2, e - 1)
        if cmd ~= "" then
          out[#out + 1] = exec_cmd(cmd)
        end
        i = e + 1
      end
    end
  end
  return table.concat(out)
end

local function evaluate(body)
  local lines = {}
  for line in body:gmatch("([^\n]*)\n?") do
    lines[#lines + 1] = line
  end
  if lines[#lines] == "" then table.remove(lines) end -- gmatch trailing empty entry

  local out = {}
  local i = 1
  while i <= #lines do
    local line = lines[i]
    if is_exec_fence(line) then
      local script_lines = {}
      i = i + 1
      while i <= #lines do
        local inner = lines[i]
        if inner:match("^%s*```") then
          break
        end
        script_lines[#script_lines + 1] = inner
        i = i + 1
      end
      out[#out + 1] = exec_cmd(table.concat(script_lines, "\n"))
      i = i + 1
    else
      out[#out + 1] = eval_inline_exec(line)
      i = i + 1
    end
  end
  local result = table.concat(out, "\n")
  if body:sub(-1) == "\n" then result = result .. "\n" end
  return result
end

local function read_file(path)
  local info = smelt.fs.stat(path)
  local content = info and smelt.fs.read(path, { max_bytes = MAX_COMMAND_FILE_BYTES })
  if not content then return nil end
  if info.size > MAX_COMMAND_FILE_BYTES then
    return content .. "\n\n[custom command file truncated at " .. tostring(MAX_COMMAND_FILE_BYTES) .. " bytes]"
  end
  return content
end

local function first_nonempty_line(body)
  for line in body:gmatch("([^\n]*)\n?") do
    local t = smelt.text.trim(line)
    if t ~= "" then return t end
  end
  return nil
end

local function trim_for_desc(s)
  if #s > 60 then
    return s:sub(1, 57) .. "…"
  end
  return s
end

local function frontmatter_string(v)
  local t = type(v)
  if t == "string" then return v end
  if t == "number" or t == "boolean" then return tostring(v) end
  return nil
end

local function file_desc(path)
  local content = read_file(path)
  if not content then return "" end
  local fm = smelt.text.frontmatter(content)
  local desc = fm and frontmatter_string(fm.description)
  if desc and desc ~= "" then
    return desc
  end
  -- Skip frontmatter manually for the body-fallback path.
  local _, body = smelt.text.frontmatter(content)
  local first = first_nonempty_line(body or content)
  if first then return trim_for_desc(first) end
  return ""
end

local function file_overrides_existing(path)
  local content = read_file(path)
  if not content then return false end
  local fm = smelt.text.frontmatter(content)
  if not fm then return false end
  local v = fm.override
  if type(v) == "boolean" then return v end
  if type(v) == "string" then
    v = smelt.text.trim(v:lower())
    return v == "true" or v == "yes" or v == "1"
  end
  return v == 1
end

-- Frontmatter keys that map to CommandOverrides.
local OVERRIDES = {
  provider = true, model = true, temperature = true, top_p = true, top_k = true,
  min_p = true, repeat_penalty = true, reasoning_effort = true,
}

local function build_overrides(fm)
  if not fm then return nil end
  local out = {}
  for k, v in pairs(fm) do
    if OVERRIDES[k] then out[k] = v end
  end
  return out
end

local function command_display(name, arg)
  if arg and arg ~= "" then
    return name .. " " .. arg
  end
  return name
end

local function run_custom(name, path, arg)
  -- File reads and shell markers both yield. Reserve the user's place in the
  -- queue in the command coroutine, before either can suspend it.
  local display = command_display(name, arg)
  local finish = __smelt_internal.engine.__prepare_command(display)
  local ok, err = pcall(function()
    local content = read_file(path)
    if not content then error("/" .. name .. ": cannot read " .. path, 0) end
    local fm, body = smelt.text.frontmatter(content)
    body = evaluate(body or "")
    if arg and arg ~= "" then body = body .. "\n\n" .. arg end
    finish({ name = name, display = display, body = body, overrides = build_overrides(fm) })
  end)
  if not ok then
    finish(nil)
    error(err, 0)
  end
end

local M = {}

local function register_dir(dir)
  local entries = smelt.fs.read_dir(dir)
  if not entries then return end

  -- Sort for deterministic registration order; the picker is sorted
  -- separately by the completer.
  local files = {}
  for _, entry in ipairs(entries) do
    local name = smelt.path.basename(entry.path) or ""
    local stem = entry.kind == "file" and name:match("^([^/.]+)%.md$")
    if stem then files[#files + 1] = { stem = stem, path = entry.path } end
  end
  table.sort(files, function(a, b) return a.stem < b.stem end) -- deterministic order

  local taken = {}
  for _, command in ipairs(smelt.cmd.list()) do taken[command.name] = true end
  for _, f in ipairs(files) do
    local stem, path = f.stem, f.path
    if taken[stem] and not file_overrides_existing(path) then
      smelt.log.warn("custom_command_skipped", {
        name = stem,
        path = path,
        error = "command `" .. stem .. "` already exists; add `override: true` to replace it",
      })
    else
      smelt.cmd.register(stem, function(ctx) run_custom(stem, path, ctx.args[1]) end, {
        description = file_desc(path),
        args = { "<arg>" },
        busy = "queue_request",
      })
    end
  end
end

function M.register_dir(dir)
  register_dir(dir)
end

function M.register_global()
  local config_dir = smelt.path.config_dir()
  if not config_dir then return end
  register_dir(smelt.path.join(config_dir, "commands"))
end

function M.register_project()
  local cwd = smelt.os.cwd()
  if not cwd or cwd == "" then return end
  register_dir(smelt.path.join(cwd, ".smelt", "commands"))
end

return M
