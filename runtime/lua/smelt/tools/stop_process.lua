-- Built-in stop_process tool: the Rust built-in, summarized by job id.

local def = smelt.tools.builtin("stop_process")
def.summary = function(args)
  return args.id or ""
end
smelt.tools.register(def)
