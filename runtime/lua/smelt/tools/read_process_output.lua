-- Built-in read_process_output tool: the Rust built-in, summarized by job id.

local def = smelt.tools.builtin("read_process_output")
def.summary = function(args)
  return args.id or ""
end
smelt.tools.register(def)
