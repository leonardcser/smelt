-- The smelt executable this session was started from. An upgrade replaces the
-- file, so running it runs the installed version.

local RUN_TIMEOUT_MS = 60 * 1000

-- Captured once per process: after an upgrade the OS may report the running
-- image under another name.
local process = smelt.state.get("executable")
if process.path == nil then process.path = smelt.os.exe_path() or false end

local M = {
  --- The path of the file, or nil if it is unknown.
  ---@type string?
  path = process.path or nil,
}

-- smelt ends its stderr with one `error:` line that names the cause.
local function cause(result)
  local last
  for line in ("\n" .. (result.stderr or "")):gmatch("\nerror: ([^\r\n]+)") do last = line end
  return last or ("exit status " .. tostring(result.exit_code))
end

--- Run `smelt <command> <args>`. Returns its stdout, or nil and a one-line
--- error. Yields.
---@param command string
---@param args string[]
---@return string?, string?
function M.run(command, args)
  if not M.path then return nil, "cannot locate the smelt executable" end
  local result, err = smelt.here.process.run(M.path, { command, table.unpack(args) }, { timeout_ms = RUN_TIMEOUT_MS })
  if not result then return nil, err or "failed to run smelt" end
  if result.timed_out then return nil, "smelt " .. command .. " timed out" end
  if result.exit_code ~= 0 then
    -- The arguments stay out of the log: they can hold the user's Lua.
    smelt.log.warn("executable.failed", {
      command = command, exit_code = result.exit_code, stderr = result.stderr,
    })
    return nil, cause(result)
  end
  return result.stdout or ""
end

return M
