if smelt.cli and smelt.events then
  --- Open a tool when smelt launches as `smelt <name>`, a subcommand that
  --- `smelt.cli.register_command` declared in `early.lua`. Once the launch
  --- is ready, calls `open(args, flags, rest)` with the subcommand's free
  --- arguments, its flag values by name and its arguments after `--`, as
  --- a slash command with the same spec gets them.
  --- `open` must show a modal overlay that fills the terminal; smelt quits
  --- once no modal overlay shows, and exits with code 1 if none ever did.
  --- It runs from the launch `ready` event, so if the config fails at
  --- launch, it never runs this session.
  --- Returns a `Reg` whose `:remove()` drops the handler before it fires.
  ---@type fun(name: string, open: fun(args: string[], flags: table<string, any>, rest: string[])): smelt.Reg
  function smelt.cli.on_command(name, open)
    return smelt.events.on("ready", function(ctx)
      if ctx.kind ~= "launch" then return end
      local command = smelt.cli.command()
      if command and command.name == name then open(command.args, command.flags, command.rest) end
    end)
  end
end
