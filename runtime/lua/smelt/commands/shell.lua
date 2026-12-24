-- `/shell command` runs a shell command on a page of its own, and `/shell`
-- opens a shell there. `:!command` is the same command.
smelt.cmd.register("shell", function(ctx)
  local command = ctx.args[1]
  if command then
    smelt.program.open({ "sh", "-c", command }, { title = command })
  else
    -- Another machine knows its own shell.
    local shell = smelt.frontend.on_session_machine() and { smelt.os.getenv("SHELL") or "sh" }
      or { "sh", "-c", 'exec "${SHELL:-sh}"' }
    smelt.program.open(shell, { keep = "never" })
  end
end, { description = "open a shell, or run a command in one", args = { "<command>" }, busy = "run" })
