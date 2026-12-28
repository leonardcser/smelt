-- The `smelt.cli.CommandSpec` of a command that shows one file.
return function(name, description)
  return {
    name = name,
    description = description,
    args = "PATH",
    args_description = "File path with optional :line:column",
    raw = true,
  }
end
