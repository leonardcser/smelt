-- Runs your tests after every turn that edited a file. If they fail, the agent gets the output and
-- goes on until they pass, three times at most.
local TESTS = {
  ["Cargo.toml"] = { "cargo", "test", "-q" },
  ["package.json"] = { "npm", "test" },
  ["go.mod"] = { "go", "test", "./..." },
  ["pyproject.toml"] = { "pytest", "-q" },
}
local edited, tries = false, 0

smelt.events.on("tool_end", function(call)
  local edit = call.tool == "edit_file" or call.tool == "write_file"
  if edit and not call.is_error then edited = true end
end)

-- A message of yours starts the count again.
smelt.events.on("input_submit", function() tries = 0 end)

local function test(command, token)
  local name = table.concat(command, " ")
  local result, err = smelt.process.run(command[1], { table.unpack(command, 2) }, { timeout_ms = 300000 })
  if not result then return smelt.notify.error(name .. ": " .. err) end
  if result.exit_code == 0 then return smelt.notify.info(name .. " passed") end
  tries = tries + 1
  if tries > 3 then return smelt.notify.warn(name .. " still fails") end
  smelt.engine.submit_command({
    name = "autotest",
    body = "The tests fail after your change. Fix them.\n\n" .. (result.stdout .. result.stderr):sub(-4000),
    -- Only if nothing else has started since.
    continuation_token = token,
  })
end

smelt.events.on("turn_end", function(turn)
  if not edited or turn.cancelled then return end
  edited = false
  for file, command in pairs(TESTS) do
    if smelt.fs.stat(file) then return smelt.spawn(function() test(command, turn.continuation_token) end) end
  end
end)
